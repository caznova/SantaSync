/// Diagnostic surfaces must not recursively reflect stored plaintext or provider URLs.
public protocol RedactedDiagnostics: CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {}

extension RedactedDiagnostics {
    public var description: String { "\(Self.self)([REDACTED])" }
    public var debugDescription: String { description }
    public var customMirror: Mirror { Mirror(self, children: [:]) }
}

extension VaultNode: RedactedDiagnostics {}
extension ServerInfo: RedactedDiagnostics {}
extension VaultDevice: RedactedDiagnostics {}
extension VaultPairingCode: RedactedDiagnostics {}
extension VaultPairedConnection: RedactedDiagnostics {}
extension PinInfo: RedactedDiagnostics {}
extension NodeSourceInfo: RedactedDiagnostics {}
extension UploadCandidate: RedactedDiagnostics {}
extension UploadConflict: RedactedDiagnostics {}
extension UploadRequest: RedactedDiagnostics {}
extension UploadOutcome: RedactedDiagnostics {}
extension VaultSnapshot: RedactedDiagnostics {}
extension TransferItem: RedactedDiagnostics {}
extension TransferManager.UploadUploadSpec: RedactedDiagnostics {}
extension VaultStoragePaths: RedactedDiagnostics {}
extension ThumbnailCache: RedactedDiagnostics {}
extension RealVaultClient: RedactedDiagnostics {}
extension DataByteSource: RedactedDiagnostics {}
extension FileHandleByteSource: RedactedDiagnostics {}
extension VaultPublishOutcome: RedactedDiagnostics {}
extension VaultGcCandidate: RedactedDiagnostics {}
extension VaultGcStatus: RedactedDiagnostics {}
extension VaultGcReport: RedactedDiagnostics {}
extension VaultGcInspection: RedactedDiagnostics {}
extension VaultManagedSweepEntry: RedactedDiagnostics {}
extension VaultManagedSweepManifest: RedactedDiagnostics {}
extension VaultManagedReceiptEntry: RedactedDiagnostics {}
extension VaultManagedSweepReceipt: RedactedDiagnostics {}
extension VaultManagedSweepPending: RedactedDiagnostics {}
extension VaultManagedPreview: RedactedDiagnostics {}
extension VaultManagedSweepOutcome: RedactedDiagnostics {}
extension PasswordChangeAuth: CustomReflectable {
    public var customMirror: Mirror { Mirror(self, children: [:]) }
}

extension VaultViewModel: RedactedDiagnostics {}
extension VaultBrowserViewModel: RedactedDiagnostics {}
extension TransferManager: RedactedDiagnostics {}
extension TransientShareExporter: RedactedDiagnostics {}
