using System.Text.Json;

namespace SsyncWinCore;

/// Non-sensitive local preferences only: no URLs, tokens, keys or file names.
public sealed class AppPreferences
{
    public static readonly int[] IdleChoices = { 5, 15, 30, 60, 0 };
    public string MountPath { get; set; } = "S:";
    public string MountMode { get; set; } = "drive";
    public bool AutoMount { get; set; } = true;
    public bool RememberWithWindowsHello { get; set; }
    public bool LockOnSleep { get; set; } = true;
    public bool LockOnScreenLock { get; set; } = true;
    public int IdleTimeoutMinutes { get; set; } = 15;
    public ulong SpaceReserveBytes { get; set; } = 1UL << 30;
    public bool ExcludeFromScreenCapture { get; set; } = true;
    public string Theme { get; set; } = "System";
    /// Fail-closed marker: set by "Lock & Require Password" before the key is deleted.
    public bool LockedMark { get; set; }

    public MountMode Mode => MountMode == "folder" ? SsyncWinCore.MountMode.Folder : SsyncWinCore.MountMode.Drive;

    private string? _path;

    public static string DefaultPath => Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "SsyncApp", "preferences.json");

    public static AppPreferences Load(string? path = null)
    {
        path ??= DefaultPath;
        AppPreferences p;
        try
        {
            var source = path == DefaultPath && !File.Exists(path)
                ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Ssync", "preferences.json")
                : path;
            p = File.Exists(source) ? JsonSerializer.Deserialize<AppPreferences>(File.ReadAllText(source)) ?? new() : new();
        }
        catch (Exception e) when (e is JsonException or IOException or UnauthorizedAccessException) { p = new() { LockedMark = true }; }
        p._path = path;
        if (!IdleChoices.Contains(p.IdleTimeoutMinutes)) p.IdleTimeoutMinutes = 15;
        if (p.Theme is not ("System" or "Light" or "Dark")) p.Theme = "System";
        if (p.MountMode is not ("drive" or "folder")) p.MountMode = "drive";
        return p;
    }

    public void Save()
    {
        if (_path == null) return;
        PrivateDirectory.Ensure(Path.GetDirectoryName(_path)!);
        var tmp = _path + "." + Guid.NewGuid().ToString("N") + ".new";
        try
        {
            using (var stream = new FileStream(tmp, FileMode.CreateNew, FileAccess.Write, FileShare.None))
                JsonSerializer.Serialize(stream, this);
            File.Move(tmp, _path, true);
        }
        finally { File.Delete(tmp); }
    }
}
