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
        DataContext = Vm;
        Vm.PropertyChanged += Changed;
        Title = "sSync";
        Render();
    }

    public void ClearInputs()
    {
        foreach (var box in new[] { TokenBox, SetupPw, SetupPw2, UnlockPw, RecoveryInput }) box.Clear();
    }

    private void Changed(object? sender, PropertyChangedEventArgs e) => Dispatcher.Invoke(Render);

    private void Render()
    {
        var alternate = App.Current.Host != HostProfile.Default;
        CancelSetup.Visibility = alternate ? Visibility.Visible : Visibility.Collapsed;
        if (Vm.Screen == AppScreen.Setup && !alternate && Vm.Status != null && HostProfile.HasAdditionalVault())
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
        var s = Vm.Status;
        MountBtn.Content = Vm.IsMounted ? "Unmount" : "Mount";
        StatusText.Text = s == null ? "" :
            $"{(s.Mounted ? $"Mounted at {s.MountPath}" : "Not mounted")}{(s.ReadOnly ? " (read-only)" : "")}\n" +
            $"{(s.Syncing ? "Syncing…" : "Up to date")} · {s.PendingUploads} pending uploads" +
            (s.FreeBytes is { } f ? $" · {VaultBrowserViewModel.FormatBytes(f)} free" : "");
        var u = Vm.Upload;
        UploadBar.Value = u is { BytesTotal: > 0 } ? (double)u.BytesDone / u.BytesTotal : 0;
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
            FillSetup();
            if (create) await Vm.CreateVaultAsync();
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

    private async void Unlock_Click(object s, RoutedEventArgs e) => await App.Current.RouteAsync(Take(UnlockPw));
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
