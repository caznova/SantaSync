using System.Diagnostics;
using System.Security.Cryptography;
using System.Text;

namespace SsyncWinCore;

public sealed record HostProfile(Guid Id)
{
    public static readonly HostProfile Default = new(Guid.Empty);
    private static string Root => Path.GetDirectoryName(AppPreferences.DefaultPath)!;
    private string Folder => Path.Combine(Root, Id.ToString("N"));
    public string PreferencesPath => Id == Guid.Empty ? AppPreferences.DefaultPath : Path.Combine(Folder, "preferences.json");
    public string? StatePath => Id == Guid.Empty ? null : Path.Combine(Folder, "state");
    public string HelloPath => Path.Combine(Id == Guid.Empty ? Root : Folder, "hello");
    public string HelloName => Id == Guid.Empty ? WindowsHelloKey.KeyName : $"{WindowsHelloKey.KeyName}-{Id:N}";

    public bool IsConfigured =>
        Id != Guid.Empty && StatePath != null &&
        File.Exists(Path.Combine(StatePath, "header")) &&
        File.Exists(Path.Combine(StatePath, "store.db"));

    public void Prepare()
    {
        PrivateDirectory.Ensure(Root);
        if (StatePath == null) return;
        PrivateDirectory.Ensure(Folder);
        PrivateDirectory.Ensure(StatePath);
    }

    /// Removes an unconfigured secondary profile directory created during a cancelled "Add Another Vault" flow.
    public void DeleteUnconfigured()
    {
        if (Id == Guid.Empty || StatePath == null) return;
        try
        {
            var info = new DirectoryInfo(Folder);
            if (!info.Exists || info.LinkTarget != null) return;
            if (File.Exists(Path.Combine(StatePath, "header")) || File.Exists(Path.Combine(StatePath, "store.db"))) return;
            Directory.Delete(Folder, recursive: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
    }

    public static bool HasAdditionalVault() => Directory.Exists(Root) && Directory.EnumerateDirectories(Root).Any(path =>
        Guid.TryParseExact(Path.GetFileName(path), "N", out var id) && id != Guid.Empty &&
        new DirectoryInfo(path).LinkTarget == null && File.Exists(Path.Combine(path, "state", "header")) &&
        File.Exists(Path.Combine(path, "state", "store.db")));

    public static async Task<HostProfile?> MatchAsync(string secret, bool recovery = false, string? defaultStateDir = null)
    {
        var exe = ProcessDaemonTransport.Locate() ?? throw new IOException();
        var start = new ProcessStartInfo(exe)
        {
            UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true, StandardInputEncoding = new UTF8Encoding(false),
        };
        if (!string.IsNullOrEmpty(defaultStateDir))
        {
            start.ArgumentList.Add("--state-dir");
            start.ArgumentList.Add(defaultStateDir);
        }
        start.ArgumentList.Add(recovery ? "--match-recovery" : "--match-password");
        using var process = Process.Start(start) ?? throw new IOException();
        var bytes = Encoding.UTF8.GetBytes(secret);
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(60));
        try
        {
            await process.StandardInput.BaseStream.WriteAsync(bytes, timeout.Token);
            CryptographicOperations.ZeroMemory(bytes);
            process.StandardInput.Close();
            var answer = await process.StandardOutput.ReadLineAsync(timeout.Token);
            await process.WaitForExitAsync(timeout.Token);
            if (process.ExitCode != 0) throw new IOException();
            if (answer == "none") return null;
            if (!Guid.TryParseExact(answer, "N", out var id)) throw new InvalidDataException();
            return new HostProfile(id);
        }
        finally
        {
            CryptographicOperations.ZeroMemory(bytes);
            if (!process.HasExited) process.Kill();
        }
    }
}
