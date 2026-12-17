import Foundation

/// Orders Keychain writes and revocation independently of the native close barrier. A slow
/// export or biometric prompt is *not* part of this queue and cannot hold up revocation.
@MainActor
final class SessionEnrollment {
    let store: any SessionKeyStore
    private(set) var consentRevision: UInt64 = 0
    private(set) var revocationFailed = false
    private var tail: Task<Void, Never>?

    init(_ store: any SessionKeyStore) { self.store = store }

    private func enqueue<T: Sendable>(_ operation: @escaping @MainActor () async -> T) -> Task<T, Never> {
        let prior = tail
        let task = Task { await prior?.value; return await operation() }
        tail = Task { _ = await task.value }
        return task
    }

    func revoke() -> Task<RevocationOutcome, Never> {
        consentRevision += 1
        let revision = consentRevision
        return Task { [store] in
            let result: RevocationOutcome
            do {
                if let keychain = store as? KeychainSessionStore {
                    let ticket = try await BlockingIO.marks.run(evenIfCancelled: true) { keychain.markForRevocation() }
                    result = try await BlockingIO.keychain.run(evenIfCancelled: true) { keychain.finishRevocation(ticket) }
                } else {
                    result = try await BlockingIO.keychain.run(evenIfCancelled: true) { store.eraseAndMarkLocked() }
                }
            } catch { result = RevocationOutcome(keyErased: false, lockedMarkStored: false) }
            if revision == consentRevision { self.revocationFailed = !result.deniesUnlock }
            return result
        }
    }

    func availability() async -> Bool {
        await enqueue { [store] in
            guard !self.revocationFailed else { return false }
            return (try? await BlockingIO.keychain.run { store.biometryStatus.canRemember && store.hasUsableSession() }) ?? false
        }.value
    }

    func save(_ key: SecretBytes, lease: SessionLease, revision: UInt64, preferences: AppPreferences) async throws {
        let result: Result<Void, Error> = await enqueue { [self, store] in
            @MainActor func current() -> Bool {
                lease.isValid && revision == consentRevision && preferences.biometricEnabled && !revocationFailed
            }
            guard current() else { return .failure(CancellationError()) }
            do {
                let ticket = try await BlockingIO.keychain.run { try lease.check(); return try store.stage(sessionKey: key) }
                // Staging can block. Leave a retired ticket behind its durable deny;
                // never remove a newer enrollment from another store instance.
                do {
                    guard current() else { throw CancellationError() }
                    try await BlockingIO.keychain.run { try lease.check(); try store.commit(ticket) }
                    return .success(())
                } catch {
                    if let keychain = store as? KeychainSessionStore {
                        _ = try? await BlockingIO.keychain.run(evenIfCancelled: true) { keychain.discardStaged(ticket) }
                    }
                    return .failure(error)
                }
            } catch { return .failure(error) }
        }.value
        try result.get()
    }
}
