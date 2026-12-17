import Foundation

/// The private string payload used to drag vault nodes inside the Vault Browser.
///
/// A dedicated prefix keeps it apart from external file drops (which arrive as `URL`s) and from any text the
/// user may drag in from another app.
public enum NodeDragPayload {
    public static let prefix = "ssync-move-nodes:"

    public static func encode(_ ids: [String]) -> String { prefix + ids.joined(separator: ",") }

    /// The node ids in `string`, or nil when it is not a vault drag payload.
    public static func decode(_ string: String) -> [String]? {
        guard string.hasPrefix(prefix) else { return nil }
        let ids = string.dropFirst(prefix.count).split(separator: ",").map(String.init).filter { !$0.isEmpty }
        return ids.isEmpty ? nil : ids
    }
}

/// Rules for picking a move target, shared by the Move sheet, drag-and-drop and Move Items Here.
public enum MoveValidation {
    /// Why `nodes` cannot be moved into `targetID`, or nil when the move is allowed.
    ///
    /// `targetPath` is the chain of folders from below the root down to the target (empty for the root); a
    /// folder may not be moved into itself or anything below it. A move into the folder that already holds
    /// every node does nothing and is refused too.
    public static func problem(moving nodes: [VaultNode], into targetID: String, targetPath: [String] = []) -> String? {
        guard !nodes.isEmpty else { return "Nothing to move." }
        let ids = Set(nodes.map(\.id))
        if ids.contains(targetID) || targetPath.contains(where: { ids.contains($0) }) {
            return "A folder can’t be moved into itself."
        }
        if nodes.allSatisfy({ $0.parentID == targetID }) {
            return nodes.count == 1 ? "The item is already in this folder." : "The items are already in this folder."
        }
        return nil
    }
}
