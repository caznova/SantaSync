using System.Security.Cryptography;
using System.Text.Json;

namespace SsyncWinCore;

public enum AppScreen { Setup, RecoveryKey, Locked, Dashboard }

/// Tray/setup/unlock/dashboard/settings state. Secrets live only in short-lived properties and are cleared ASAP.
public sealed class VaultViewModel : ObservableObject
{
    public const int RecoveryKeyLength = 52;
    private readonly DaemonClient _client;
    private readonly ISessionKeyStore? _keyStore;
    public AppPreferences Preferences { get; }

    public VaultViewModel(DaemonClient client, AppPreferences prefs, ISessionKeyStore? keyStore = null)
    {
        _client = client;
        Preferences = prefs;
        _keyStore = keyStore;
        _client.EventReceived += OnEvent;
        _client.TransportTerminated += _ => ClearPendingRecoveryKey();
    }

    private AppScreen _screen = AppScreen.Setup;
    private DaemonStatus? _status;
    private string? _error, _info, _pendingRecoveryKey;
    private bool _busy, _recoveryKeyConfirmed, _trustCheckpoint;
    private UploadProgress? _upload;

    public AppScreen Screen { get => _screen; private set => Set(ref _screen, value); }
    public DaemonStatus? Status { get => _status; private set { if (Set(ref _status, value)) { OnPropertyChanged(nameof(IsMounted)); OnPropertyChanged(nameof(IsReadOnly)); OnPropertyChanged(nameof(LastSyncTime)); } } }
    public string LastSyncTime => SyncTime.Format(Status?.LastSyncAtMs);
    public bool PairingAwaitingPassword { get; private set; }
    public bool IsMounted => Status?.Mounted == true;
    public bool IsReadOnly => Status?.ReadOnly == true;
    public string? ErrorMessage { get => _error; set => Set(ref _error, value); }
    public string? InfoMessage { get => _info; set => Set(ref _info, value); }
    public bool IsBusy { get => _busy; private set => Set(ref _busy, value); }
    public UploadProgress? Upload { get => _upload; private set => Set(ref _upload, value); }

    // Setup fields (password fields are cleared after every attempt).
    public string ServerUrl { get; set; } = "";
    public string Token { get; set; } = "";
    public string DeviceName { get; set; } = Environment.MachineName;
    public string Password { get; set; } = "";
    public string ConfirmPassword { get; set; } = "";
    public string RecoveryKeyInput { get; set; } = "";
    public bool TrustCheckpoint { get => _trustCheckpoint; set => Set(ref _trustCheckpoint, value); }

    /// The one-time recovery key shown after Create Vault / rotation, kept until the user confirms it was saved.
    public string? PendingRecoveryKey { get => _pendingRecoveryKey; private set => Set(ref _pendingRecoveryKey, value); }
    public bool RecoveryKeyConfirmed { get => _recoveryKeyConfirmed; set => Set(ref _recoveryKeyConfirmed, value); }
    public bool CanUseWindowsHello => Preferences.RememberWithWindowsHello && !Preferences.LockedMark && _keyStore?.HasKey == true;

    private void OnEvent(DaemonEvent e)
    {
        try
        {
            switch (e.Name)
            {
                case "state_changed":
                    var next = e.As<DaemonStatus>();
                    if (next.VaultState != "unlocked") ClearPendingRecoveryKey();
                    Apply(next.VaultState == "unlocked" && Status is { VaultState: "unlocked" } previous
                        ? next with
                        {
                            MountPath = next.Mounted ? next.MountPath ?? previous.MountPath : null,
                            MountMode = next.Mounted ? next.MountMode ?? previous.MountMode : null,
                            ServerUrl = next.ServerUrl ?? previous.ServerUrl,
                            DeviceName = next.DeviceName ?? previous.DeviceName,
                            PinCount = next.PinCount ?? previous.PinCount,
                            TrashCount = next.TrashCount ?? previous.TrashCount,
                            Storage = next.Storage ?? previous.Storage,
                            LastSyncAtMs = next.LastSyncAtMs ?? previous.LastSyncAtMs,
                            FreeBytes = next.FreeBytes ?? previous.FreeBytes,
                            SpaceReserveBytes = next.SpaceReserveBytes ?? previous.SpaceReserveBytes,
                        }
                        : next);
                    break;
                case "upload_progress": Upload = e.As<UploadProgress>(); break;
                case "mount_changed":
                    var m = e.As<MountChanged>();
                    if (Status != null) Status = Status with { Mounted = m.Mounted, MountPath = m.Mounted ? m.MountPath ?? Status.MountPath : null, MountMode = m.MountMode };
                    break;
                case "error":
                    ErrorMessage = UserMessage(e.Data.TryGetProperty("code", out var c) ? c.GetString() : null);
                    break;
            }
        }
        catch (JsonException) { }
    }

    private void Apply(DaemonStatus s)
    {
        if (s.VaultState != "locked") PairingAwaitingPassword = false;
        Status = s;
        if (PendingRecoveryKey != null) { Screen = AppScreen.RecoveryKey; return; }
        Screen = s.VaultState switch { "unlocked" => AppScreen.Dashboard, "locked" => AppScreen.Locked, _ => AppScreen.Setup };
    }

    public static string UserMessage(string? code) => code switch
    {
        "folder_sync_busy" => "A sync is running. Try again when it finishes.",
        "folder_sync_overlap" => "Choose folders that do not overlap an existing sync pair.",
        "folder_sync_root_replaced" => "The local folder path changed. Check the folder pair before syncing.",
        "folder_sync_unsafe_path" => "The folder pair contains a Windows-incompatible name, collision or linked path.",
        DaemonErrorCodes.WrongPassword => "Incorrect password or recovery key.",
        DaemonErrorCodes.Network => "Can't reach the server. Check the address and your connection.",
        DaemonErrorCodes.Unauthorized => "The server rejected the access token.",
        DaemonErrorCodes.Forbidden => "This token is read-only.",
        DaemonErrorCodes.NoSpace => "Not enough local disk space.",
        DaemonErrorCodes.MountFailed => "Couldn't mount the vault drive.",
        DaemonErrorCodes.AlreadyMounted => "The vault is already mounted.",
        DaemonErrorCodes.InvalidArgument => "Check the details and try again.",
        DaemonErrorCodes.NotFound => "The requested item was not found.",
        DaemonErrorCodes.Locked => "The vault is locked.",
        DaemonErrorCodes.UploadBusy => "The server is busy. Uploads will retry shortly.",
        DaemonErrorCodes.RateLimited => "Too many requests. Please wait a moment and try again.",
        DaemonErrorCodes.PolicyBlocked => "Transfers are paused by your transfer policy.",
        DaemonErrorCodes.Transport => "The background helper stopped. Restart Ssync.",
        _ => "Something went wrong. Please try again.",
    };

    private async Task<bool> Run(Func<Task> action)
    {
        IsBusy = true;
        ErrorMessage = null;
        try { await action(); return true; }
        catch (DaemonException e) { ErrorMessage = UserMessage(e.Code); return false; }
        finally { IsBusy = false; }
    }

    public Task<bool> RefreshAsync() => Run(async () => Apply(await _client.StatusAsync()));

    public static string? ValidateNewPassword(string pw, string confirm) =>
        pw.Length < 8 ? "Use at least 8 characters." : pw != confirm ? "Passwords don't match." : null;

    public async Task<bool> TestConnectionAsync()
    {
        InfoMessage = null;
        return await Run(async () =>
        {
            var r = await _client.ProbeServerAsync(ServerUrl.Trim(), Token);
            InfoMessage = r.VaultInitialized ? "Connected. A vault exists: join it." : "Connected. No vault yet: create one.";
        });
    }

    public async Task<bool> CreateVaultAsync()
    {
        if (ValidateNewPassword(Password, ConfirmPassword) is { } err) { ErrorMessage = err; return false; }
        try
        {
            return await Run(async () =>
            {
                var r = await _client.InitVaultAsync(ServerUrl.Trim(), Token, DeviceName, Password);
                RecoveryKeyConfirmed = false;
                PendingRecoveryKey = r.RecoveryKey;
                if (r.Unconfirmed) ErrorMessage = "The server did not confirm the vault change. Save this recovery key before checking the server.";
                Screen = AppScreen.RecoveryKey;
            });
        }
        finally { ClearSecrets(); }
    }

    /// Dismisses the one-time recovery key only after the confirmation checkbox is ticked.
    public async Task<bool> FinishRecoveryKeyAsync()
    {
        if (!RecoveryKeyConfirmed || PendingRecoveryKey == null) return false;
        PendingRecoveryKey = null;
        RecoveryKeyConfirmed = false;
        await RefreshAsync();
        return true;
    }

    public async Task<bool> JoinVaultAsync()
    {
        try
        {
            return await Run(async () =>
            {
                await _client.ConfigureAndJoinAsync(ServerUrl.Trim(), Token, DeviceName, Password, TrustCheckpoint);
                Apply(await _client.StatusAsync());
            });
        }
        finally { ClearSecrets(); }
    }

    public async Task<bool> JoinWithPairingLinkAsync(string uri)
    {
        try
        {
            uri = uri.Trim();
            var device = DeviceName.Trim();
            if (!uri.StartsWith("ssync://pair?", StringComparison.Ordinal) || System.Text.Encoding.UTF8.GetByteCount(device) is < 1 or > 64)
            {
                ErrorMessage = "Enter a valid pairing link and a device name (1–64 UTF-8 bytes).";
                return false;
            }
            if (string.IsNullOrEmpty(Password)) { ErrorMessage = "Enter your vault password."; return false; }
            return await Run(async () =>
            {
                await _client.JoinWithPairingUriAsync(uri, device);
                PairingAwaitingPassword = true;
                Apply(await _client.StatusAsync());
                await UnlockPasswordAsync();
            });
        }
        finally { ClearSecrets(); }
    }

    public Task<bool> CancelPairingAsync() => Run(async () =>
    {
        if (!PairingAwaitingPassword) return;
        await _client.LockAsync();
        Apply(await _client.StatusAsync());
    });

    public async Task<bool> UnlockWithPasswordAsync()
    {
        try
        {
            return await Run(UnlockPasswordAsync);
        }
        finally { ClearSecrets(); }
    }

    private async Task UnlockPasswordAsync()
    {
        var paired = PairingAwaitingPassword;
        await _client.UnlockPasswordAsync(Password, Preferences.MountPath, Preferences.AutoMount, Preferences.Mode);
        await AfterUnlockAsync();
        if (paired)
        {
            if (TrustCheckpoint) await _client.SetCheckpointTrustAsync(true);
            await _client.SyncNowAsync();
        }
    }

    public async Task<bool> UnlockWithRecoveryKeyAsync()
    {
        try
        {
            return await Run(async () =>
            {
                await _client.UnlockRecoveryKeyAsync(RecoveryKeyInput.Trim(), Preferences.MountPath, Preferences.AutoMount, Preferences.Mode);
                await AfterUnlockAsync();
            });
        }
        finally { ClearSecrets(); }
    }

    /// Fails closed: refuses while LockedMark is set ("Lock & Require Password").
    public async Task<bool> UnlockWithWindowsHelloAsync()
    {
        if (!CanUseWindowsHello || _keyStore == null) { ErrorMessage = "Enter your password to unlock."; return false; }
        var key = await _keyStore.LoadAsync("Unlock your Ssync vault");
        if (key == null) { ErrorMessage = "Windows Hello was cancelled."; return false; }
        try
        {
            if (Preferences.LockedMark) { ErrorMessage = "Enter your password to unlock."; return false; }
            return await Run(async () =>
            {
                await _client.UnlockSessionKeyAsync(key, Preferences.MountPath, Preferences.AutoMount, Preferences.Mode);
                Apply(await _client.StatusAsync());
            });
        }
        finally { CryptographicOperations.ZeroMemory(key); }
    }

    private async Task AfterUnlockAsync()
    {
        Preferences.LockedMark = false;
        Preferences.Save();
        if (Preferences.RememberWithWindowsHello && _keyStore != null)
        {
            try
            {
                var key = await _client.ExportSessionKeyAsync();
                try { _keyStore.Save(key); }
                finally { CryptographicOperations.ZeroMemory(key); }
            }
            catch (Exception e) when (e is IOException or CryptographicException or PlatformNotSupportedException
                or UnauthorizedAccessException or DaemonException)
            {
                // Enrollment is refused on unsupported devices: the toggle turns back off, password unlock is untouched.
                Preferences.RememberWithWindowsHello = false;
                try { Preferences.Save(); } catch (IOException) { }
                InfoMessage = "Windows Hello unlock is unavailable on this device.";
            }
        }
        Apply(await _client.StatusAsync());
    }

    public event Action? Locked;

    /// Lock. With requirePassword the LockedMark is persisted *before* the key delete so a failed delete still fails closed.
    public async Task LockAsync(bool requirePassword = false)
    {
        Locked?.Invoke();
        ClearPendingRecoveryKey();
        if (requirePassword)
        {
            Preferences.LockedMark = true;
            try { Preferences.Save(); } catch (IOException) { }
            try { _keyStore?.Delete(); } catch (Exception) { }
        }
        ClearSecrets();
        await Run(async () => { await _client.LockAsync(); Apply(await _client.StatusAsync()); });
        Upload = null;
        if (Screen is AppScreen.Dashboard or AppScreen.RecoveryKey) Screen = AppScreen.Locked;
    }

    public Task<bool> ToggleMountAsync() => Run(async () =>
    {
        if (IsMounted) await _client.UnmountAsync();
        else await _client.MountAsync(Preferences.MountPath, Preferences.Mode);
        Apply(await _client.StatusAsync());
    });

    public Task<bool> SyncNowAsync() => Run(() => _client.SyncNowAsync());

    public Task<bool> UploadDroppedAsync(IEnumerable<string> paths) => Run(async () =>
    {
        foreach (var p in paths)
        {
            if (Directory.Exists(p)) await _client.ImportFolderAsync(p, "/" + Path.GetFileName(Path.TrimEndingDirectorySeparator(p)), true, 4);
            else await _client.UploadFileAsync(p, VaultNode.RootId, null, null, ConflictPolicy.KeepBoth, true, Guid.NewGuid().ToString("N"));
        }
    });

    public async Task<bool> ChangePasswordAsync(string? currentPassword, string? recoveryKey, string newPassword, string confirm)
    {
        if (ValidateNewPassword(newPassword, confirm) is { } err) { ErrorMessage = err; return false; }
        if (string.IsNullOrEmpty(currentPassword) == string.IsNullOrEmpty(recoveryKey)) { ErrorMessage = "Enter the current password or the recovery key."; return false; }
        var ok = await Run(() => _client.ChangePasswordAsync(string.IsNullOrEmpty(currentPassword) ? null : currentPassword, recoveryKey, newPassword));
        if (ok) InfoMessage = "Password changed.";
        return ok;
    }

    public async Task<bool> RotateRecoveryKeyAsync(string? currentPassword, string? recoveryKey)
    {
        if (string.IsNullOrEmpty(currentPassword) == string.IsNullOrEmpty(recoveryKey)) { ErrorMessage = "Enter the current password or the recovery key."; return false; }
        return await Run(async () =>
        {
            var r = await _client.RotateRecoveryKeyAsync(string.IsNullOrEmpty(currentPassword) ? null : currentPassword, recoveryKey);
            RecoveryKeyConfirmed = false;
            PendingRecoveryKey = r.RecoveryKey;
            if (r.Unconfirmed) ErrorMessage = "The server did not confirm the rotation. Save this key and keep the previous key until you verify the change.";
            Screen = AppScreen.RecoveryKey;
        });
    }

    public Task<bool> ApplySpaceReserveAsync() => Run(async () => { await _client.SetSpaceReserveAsync(Preferences.SpaceReserveBytes); Preferences.Save(); });

    public async Task<uint?> GetVersionHistoryLimitAsync()
    {
        uint? limit = null;
        await Run(async () => limit = (await _client.VersionHistoryLimitAsync()).MaxVersions);
        return limit;
    }

    public async Task<bool> ApplyVersionHistoryLimitAsync(uint maxVersions)
    {
        if (maxVersions is < 1 or > 50) { ErrorMessage = "Enter a version limit between 1 and 50."; return false; }
        var ok = await Run(async () => await _client.SetVersionHistoryLimitAsync(maxVersions));
        if (ok) InfoMessage = $"Version history limit set to {maxVersions}.";
        return ok;
    }

    public Task<bool> ResetAsync() => Run(async () =>
    {
        await _client.ResetAsync();
        try { _keyStore?.Delete(); } catch (Exception) { }
        ClearPendingRecoveryKey();
        Apply(await _client.StatusAsync());
    });

    private void ClearPendingRecoveryKey()
    {
        PendingRecoveryKey = null;
        RecoveryKeyConfirmed = false;
    }

    private void ClearSecrets()
    {
        Password = "";
        ConfirmPassword = "";
        RecoveryKeyInput = "";
        Token = "";
    }
}
