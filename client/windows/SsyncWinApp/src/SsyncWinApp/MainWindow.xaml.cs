using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using SsyncWinApp.Platform;
using SsyncWinCore;

namespace SsyncWinApp;

public partial class MainWindow : Window
{
    private VaultViewModel Vm => App.Current.Vault;

    public MainWindow()
    {
        InitializeComponent();
        BindVault();
        App.Shield(this);
        Drop += async (_, e) =>
        {
            if (Vm.Screen == AppScreen.Dashboard && e.Data.GetData(DataFormats.FileDrop) is string[] paths) await Vm.UploadDroppedAsync(paths);
        };
        Render();
    }

    public void BindVault()
    {
        if (DataContext is VaultViewModel old) old.PropertyChanged -= Changed;
        ClearInputs();
        if (string.IsNullOrWhiteSpace(Vm.ServerUrl))
        {
            var defaultUrl = Environment.GetEnvironmentVariable("SSYNC_DEFAULT_SERVER_URL");
            if (string.IsNullOrWhiteSpace(defaultUrl))
            {
                var hintFile = Path.Combine(AppContext.BaseDirectory, "default-server-url.txt");
                if (File.Exists(hintFile)) defaultUrl = File.ReadAllText(hintFile).Trim();
            }
            if (!string.IsNullOrWhiteSpace(defaultUrl)) Vm.ServerUrl = defaultUrl;
        }
        DataContext = Vm;
        Vm.PropertyChanged += Changed;
        Title = "sSync";
        Render();
    }

    public void ClearInputs()
    {
        foreach (var box in new[] { TokenBox, SetupPw, SetupPw2, UnlockPw, RecoveryInput, PairingLink }) box.Clear();
    }

    private void Changed(object? sender, PropertyChangedEventArgs e) => Dispatcher.Invoke(Render);

    private void Render()
    {
        var alternate = App.Current.Host != HostProfile.Default;
        CancelSetup.Visibility = alternate ? Visibility.Visible : Visibility.Collapsed;
        ErrorBanner.Visibility = string.IsNullOrEmpty(Vm.ErrorMessage) ? Visibility.Collapsed : Visibility.Visible;
        InfoBanner.Visibility = string.IsNullOrEmpty(Vm.InfoMessage) ? Visibility.Collapsed : Visibility.Visible;

        var s = Vm.Status;
        UpdateHeaderBadge(s);

        CancelPairing.Visibility = Vm.PairingAwaitingPassword ? Visibility.Visible : Visibility.Collapsed;
        RecoveryUnlock.Visibility = Vm.PairingAwaitingPassword ? Visibility.Collapsed : Visibility.Visible;
        if (Vm.Screen == AppScreen.Setup && !alternate && s != null && HostProfile.HasAdditionalVault())
        {
            SetupPanel.Visibility = Visibility.Collapsed;
            LockedPanel.Visibility = Visibility.Visible;
            RecoveryPanel.Visibility = DashPanel.Visibility = Visibility.Collapsed;
            return;
        }
        SetupPanel.Visibility = Show(AppScreen.Setup);
        RecoveryPanel.Visibility = Show(AppScreen.RecoveryKey);
        LockedPanel.Visibility = Show(AppScreen.Locked);
        DashPanel.Visibility = Show(AppScreen.Dashboard);

        MountBtn.Content = Vm.IsMounted ? "Unmount Drive" : "Mount Drive";
        if (s != null)
        {
            MountMetricValue.Text = s.Mounted ? (s.MountPath ?? "Mounted") : "Not Mounted";
            MountMetricSub.Text = s.Mounted
                ? (s.MountMode == "folder" ? "Local folder mount" : "Virtual drive letter")
                : "Ready to mount";

            SyncMetricValue.Text = s.Syncing ? "Syncing…" : (s.ReadOnly ? "Read-Only" : "Up to Date");
            SyncMetricSub.Text = $"Head #{s.HeadSeq} · {s.PendingUploads} pending";

            var pins = s.PinCount ?? 0;
            var trash = s.TrashCount ?? 0;
            StorageMetricValue.Text = $"{pins} Pinned";
            StorageMetricSub.Text = s.FreeBytes is { } free
                ? $"{trash} Trash · {VaultBrowserViewModel.FormatBytes(free)} free"
                : $"{trash} in Trash";

            StatusText.Text = string.IsNullOrEmpty(s.DeviceName)
                ? (s.ReadOnly ? "Connected with a read-only access token." : "End-to-end encrypted connection active.")
                : $"Device: {s.DeviceName}{(s.ReadOnly ? " · Read-Only Token" : "")}";
        }
        else
        {
            StatusText.Text = "";
        }

        var u = Vm.Upload;
        if (u is { BytesTotal: > 0 } && u.Phase is not ("done" or "cancelled" or "failed"))
        {
            UploadBar.Visibility = Visibility.Visible;
            UploadBar.Value = (double)u.BytesDone / u.BytesTotal;
            UploadHintText.Text = $"{u.Phase}: {VaultBrowserViewModel.FormatBytes(u.BytesDone)} / {VaultBrowserViewModel.FormatBytes(u.BytesTotal)}";
        }
        else
        {
            UploadBar.Visibility = Visibility.Collapsed;
            UploadBar.Value = 0;
            UploadHintText.Text = "Or open Vault Browser for full file explorer, previews, Trash & Version History.";
        }
    }

    private void UpdateHeaderBadge(DaemonStatus? s)
    {
        var res = Application.Current.Resources;
        if (Vm.Screen == AppScreen.Dashboard && s != null)
        {
            BrandGlyph.Text = "\uE785"; // Unlocked shield/lock
            HeaderSubtitle.Text = !string.IsNullOrEmpty(s.DeviceName)
                ? $"{s.DeviceName}{(s.Mounted ? $" · {s.MountPath}" : "")}"
                : (s.Mounted ? $"Mounted at {s.MountPath}" : "Unlocked encrypted vault");
            if (s.ReadOnly)
            {
                HeaderStatusText.Text = "Read-Only";
                HeaderStatusDot.Fill = (System.Windows.Media.Brush)res["WarningBrush"];
            }
            else if (s.Syncing)
            {
                HeaderStatusText.Text = "Syncing…";
                HeaderStatusDot.Fill = (System.Windows.Media.Brush)res["AccentBrandBrush"];
            }
            else
            {
                HeaderStatusText.Text = s.Mounted ? "Mounted" : "Unlocked";
                HeaderStatusDot.Fill = (System.Windows.Media.Brush)res["SuccessBrush"];
            }
        }
        else if (Vm.Screen == AppScreen.RecoveryKey)
        {
            BrandGlyph.Text = "\uE8D7";
            HeaderSubtitle.Text = "One-time recovery key backup";
            HeaderStatusText.Text = "Action Required";
            HeaderStatusDot.Fill = (System.Windows.Media.Brush)res["WarningBrush"];
        }
        else if (Vm.Screen == AppScreen.Locked)
        {
            BrandGlyph.Text = "\uE72E";
            HeaderSubtitle.Text = "Zero-knowledge encrypted vault";
            HeaderStatusText.Text = "Locked";
            HeaderStatusDot.Fill = (System.Windows.Media.Brush)res["TextMutedBrush"];
        }
        else
        {
            BrandGlyph.Text = "\uE753";
            HeaderSubtitle.Text = "Zero-knowledge encrypted vault";
            HeaderStatusText.Text = "Setup";
            HeaderStatusDot.Fill = (System.Windows.Media.Brush)res["AccentBrandBrush"];
        }
    }

    private Visibility Show(AppScreen s) => Vm.Screen == s ? Visibility.Visible : Visibility.Collapsed;

    /// Moves PasswordBox contents into the view model and clears the boxes immediately.
    private static string Take(PasswordBox b)
    {
        var v = b.Password;
        b.Clear();
        return v;
    }

    private void FillSetup()
    {
        Vm.Token = Take(TokenBox);
        Vm.Password = Take(SetupPw);
        Vm.ConfirmPassword = Take(SetupPw2);
    }

    private async void Test_Click(object s, RoutedEventArgs e)
    {
        Vm.Token = TokenBox.Password;
        await Vm.TestConnectionAsync();
        Vm.Token = "";
    }

    private async void Create_Click(object s, RoutedEventArgs e) => await SetupAsync(true);
    private async void Join_Click(object s, RoutedEventArgs e) => await SetupAsync(false);

    private async Task SetupAsync(bool create)
    {
        if (Vm.IsBusy || App.Current.Switching) return;
        IsEnabled = false;
        try
        {
            if (!await PasswordAvailableAsync(Vm, SetupPw.Password)) return;
            using var pending = SetupPw.SecurePassword;
            if (pending.Length == 0) return;
            var pairing = create ? "" : Take(PairingLink);
            FillSetup();
            if (create) await Vm.CreateVaultAsync();
            else if (!string.IsNullOrWhiteSpace(pairing)) await Vm.JoinWithPairingLinkAsync(pairing);
            else await Vm.JoinVaultAsync();
        }
        finally { IsEnabled = true; }
    }

    internal static async Task<bool> PasswordAvailableAsync(VaultViewModel vm, string password)
    {
        if (string.IsNullOrEmpty(password)) { vm.ErrorMessage = "Enter a password."; return false; }
        try
        {
            if (await HostProfile.MatchAsync(password) == null) return true;
            vm.ErrorMessage = "Choose a different password.";
        }
        catch (Exception ex) when (ex is IOException or InvalidDataException or UnauthorizedAccessException or
            InvalidOperationException or OperationCanceledException or System.ComponentModel.Win32Exception)
        {
            vm.ErrorMessage = "Could not verify the password.";
        }
        return false;
    }

    private void CopyKey_Click(object s, RoutedEventArgs e)
    {
        if (Vm.PendingRecoveryKey is { } k) ConcealedClipboard.SetSecret(k);
    }

    private async void FinishKey_Click(object s, RoutedEventArgs e)
    {
        ConcealedClipboard.ClearIfOurs();
        await Vm.FinishRecoveryKeyAsync();
    }

    private void PairingLink_Changed(object s, RoutedEventArgs e)
    {
        if (JoinBtn != null)
            JoinBtn.Content = string.IsNullOrWhiteSpace(PairingLink.Password) ? "Join Existing Vault" : "Join with Pairing Link";
    }

    private async void Unlock_Click(object s, RoutedEventArgs e)
    {
        if (!Vm.PairingAwaitingPassword) { await App.Current.RouteAsync(Take(UnlockPw)); return; }
        if (Vm.IsBusy || App.Current.Switching) return;
        IsEnabled = false;
        try
        {
            if (!await PasswordAvailableAsync(Vm, UnlockPw.Password)) return;
            Vm.Password = Take(UnlockPw);
            await Vm.UnlockWithPasswordAsync();
        }
        finally { IsEnabled = true; }
    }
    private async void CancelPairing_Click(object s, RoutedEventArgs e)
    {
        if (Vm.IsBusy || !Vm.PairingAwaitingPassword) return;
        UnlockPw.Clear();
        await Vm.CancelPairingAsync();
    }

    private async void UnlockKey_Click(object s, RoutedEventArgs e) => await App.Current.RouteAsync(Take(RecoveryInput), recovery: true);
    private async void Hello_Click(object s, RoutedEventArgs e) => await Vm.UnlockWithWindowsHelloAsync();
    private async void Mount_Click(object s, RoutedEventArgs e) => await Vm.ToggleMountAsync();
    private async void Sync_Click(object s, RoutedEventArgs e) => await Vm.SyncNowAsync();
    private async void AddHost_Click(object sender, RoutedEventArgs e) => await App.Current.RouteAsync(null, setup: true);
    private async void CancelSetup_Click(object sender, RoutedEventArgs e) => await App.Current.RouteAsync(null);

    private void Browse_Click(object s, RoutedEventArgs e) => App.Current.ShowBrowser();
    private void Settings_Click(object s, RoutedEventArgs e) => App.Current.ShowSettings();
    private async void Lock_Click(object s, RoutedEventArgs e) => await App.Current.LockAsync(false);
    private async void LockHard_Click(object s, RoutedEventArgs e) => await App.Current.LockAsync(true);

    private void OpenDrive_Click(object s, RoutedEventArgs e)
    {
        if (Vm.Status?.MountPath is { Length: > 0 } p && Directory.Exists(p.EndsWith(':') ? p + "\\" : p))
            Process.Start(new ProcessStartInfo("explorer.exe", $"\"{(p.EndsWith(':') ? p + "\\" : p)}\"") { UseShellExecute = false });
    }

    /// Closing hides to the tray (menu-bar parity with macOS); secrets typed but not submitted are dropped.
    protected override void OnClosing(CancelEventArgs e)
    {
        ClearInputs();
        ConcealedClipboard.ClearIfOurs();
        e.Cancel = true;
        Hide();
        base.OnClosing(e);
    }
}
