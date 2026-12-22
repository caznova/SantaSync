using System.Globalization;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Threading;
using Microsoft.Win32;
using SsyncWinApp.Platform;
using SsyncWinCore;

namespace SsyncWinApp;

public partial class SettingsWindow : Window
{
    private VaultViewModel Vm => App.Current.Vault;
    private AppPreferences P => Vm.Preferences;
    private readonly VaultBrowserViewModel _browser = App.Current.Browser;
    private readonly DaemonClient _client = App.Current.Client;
    private readonly DispatcherTimer _pairTimer = new();
    private DevicePairing? _pairing;
    private bool _updating, _closed, _refreshFolders;

    public SettingsWindow()
    {
        InitializeComponent();
        DataContext = Vm;
        ConnectionsCard.DataContext = FoldersCard.DataContext = _browser;
        _pairTimer.Tick += (_, _) => ClearPairing();
        _client.EventReceived += OnDaemonEvent;
        App.Current.WipeRequested += ClearPairing;
        if (App.Current.Host != HostProfile.Default || HostProfile.HasAdditionalVault()) HelloBox.Visibility = Visibility.Collapsed;
        App.Shield(this);
        var used = DriveInfo.GetDrives().Select(d => d.Name[..2].ToUpperInvariant()).ToHashSet();
        DriveBox.ItemsSource = Enumerable.Range('D', 23).Select(c => $"{(char)c}:").Where(d => !used.Contains(d) || d == P.MountPath.ToUpperInvariant()).ToList();
        IdleBox.ItemsSource = AppPreferences.IdleChoices.Select(m => m == 0 ? "Never" : $"{m} minutes").ToList();
        IdleBox.SelectedIndex = Array.IndexOf(AppPreferences.IdleChoices, P.IdleTimeoutMinutes);
        ThemeBox.ItemsSource = new[] { "System", "Light", "Dark" };
        ThemeBox.SelectedItem = P.Theme;
        ReserveBox.Text = (P.SpaceReserveBytes / (double)(1UL << 30)).ToString("0.#", CultureInfo.CurrentCulture);
        if (P.Mode == MountMode.Folder) { FolderMode.IsChecked = true; FolderPath.Text = P.MountPath; }
        else { DriveMode.IsChecked = true; DriveBox.SelectedItem = P.MountPath.ToUpperInvariant(); }
        Mode_Changed(this, new RoutedEventArgs());
        Vm.PropertyChanged += OnVmChanged;
        UpdateBanners();
        Loaded += async (_, _) =>
        {
            if (await Vm.GetVersionHistoryLimitAsync() is { } limit)
                VersionLimitBox.Text = limit.ToString(CultureInfo.InvariantCulture);
            await UpdateConnectionsAsync(RefreshConnectionsAsync);
        };
    }

    private void OnVmChanged(object? sender, System.ComponentModel.PropertyChangedEventArgs e)
    {
        if (e.PropertyName == nameof(VaultViewModel.Screen) && Vm.Screen != AppScreen.Dashboard) ClearPairing();
        if (e.PropertyName is nameof(VaultViewModel.ErrorMessage) or nameof(VaultViewModel.InfoMessage))
            Dispatcher.Invoke(UpdateBanners);
    }

    private void UpdateBanners()
    {
        SettingsErrorBanner.Visibility = string.IsNullOrEmpty(Vm.ErrorMessage) ? Visibility.Collapsed : Visibility.Visible;
        SettingsInfoBanner.Visibility = string.IsNullOrEmpty(Vm.InfoMessage) ? Visibility.Collapsed : Visibility.Visible;
    }

    private async void OnDaemonEvent(DaemonEvent e)
    {
        if (e.Name != "sync_folders_changed" || _closed || Vm.Screen != AppScreen.Dashboard) return;
        if (_updating) { _refreshFolders = true; return; }
        await UpdateConnectionsAsync(() => _browser.RefreshSyncFoldersAsync(), showError: false);
    }

    private async Task UpdateConnectionsAsync(Func<Task> action, bool showError = true)
    {
        if (_updating || _closed || Vm.Screen != AppScreen.Dashboard) return;
        _updating = true;
        ConnectionsCard.IsEnabled = FoldersCard.IsEnabled = false;
        try
        {
            if (showError) Vm.ErrorMessage = null;
            await action();
            if (showError && !_closed && Vm.Screen == AppScreen.Dashboard && _browser.ErrorMessage is { } error)
                Vm.ErrorMessage = error;
        }
        finally
        {
            _updating = false;
            ConnectionsCard.IsEnabled = FoldersCard.IsEnabled = true;
        }
        if (_refreshFolders)
        {
            _refreshFolders = false;
            await UpdateConnectionsAsync(() => _browser.RefreshSyncFoldersAsync(), showError: false);
        }
    }

    private async Task RefreshConnectionsAsync()
    {
        var generation = _browser.Generation;
        var error = await _browser.RefreshDevicesAsync() ? null : _browser.ErrorMessage;
        if (generation != _browser.Generation || _closed) return;
        if (!await _browser.RefreshQuotaAsync()) error ??= _browser.ErrorMessage;
        if (generation != _browser.Generation || _closed) return;
        if (!await _browser.RefreshSyncFoldersAsync()) error ??= _browser.ErrorMessage;
        if (generation == _browser.Generation && !_closed) _browser.ErrorMessage = error;
    }

    private async void ConnectionsRefresh_Click(object s, RoutedEventArgs e) => await UpdateConnectionsAsync(RefreshConnectionsAsync);

    private void ClearPairing()
    {
        _pairTimer.Stop();
        _pairing = null;
        PairResult.Visibility = Visibility.Collapsed;
        PairQr.Source = null;
        PairExpiry.Text = "";
    }

    private void PairPanel_Collapsed(object s, RoutedEventArgs e) => ClearPairing();

    private async void Pair_Click(object s, RoutedEventArgs e) => await UpdateConnectionsAsync(async () =>
    {
        ClearPairing();
        if (await _browser.CreateDevicePairingAsync((string)((ComboBoxItem)PairRole.SelectedItem).Tag) is not { } pairing
            || _closed || Vm.Screen != AppScreen.Dashboard || !PairPanel.IsExpanded) return;
        var width = pairing.Width;
        if (width is < 21 or > 177 || pairing.Modules?.Length != width * width || string.IsNullOrEmpty(pairing.Uri))
        {
            Vm.ErrorMessage = "The helper returned an invalid pairing code.";
            return;
        }
        var now = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
        if (pairing.ExpiresAtMs <= now || pairing.ExpiresAtMs > now + 900000)
        {
            Vm.ErrorMessage = "The pairing link has expired or the server clock is out of sync.";
            return;
        }
        var dpi = VisualTreeHelper.GetDpi(this).DpiScaleX;
        var pixels = Math.Max(3, (int)(240 * dpi / (width + 8)));
        var unit = pixels / dpi;
        var side = (width + 8) * unit;
        var modules = new GeometryGroup { FillRule = FillRule.Nonzero };
        for (var y = 0; y < width; y++)
            for (var x = 0; x < width; x++)
                if (pairing.Modules[y * width + x])
                    modules.Children.Add(new RectangleGeometry(new Rect((x + 4) * unit, (y + 4) * unit, unit, unit)));
        var drawing = new DrawingGroup();
        drawing.Children.Add(new GeometryDrawing(Brushes.White, null, new RectangleGeometry(new Rect(0, 0, side, side))));
        drawing.Children.Add(new GeometryDrawing(Brushes.Black, null, modules));
        var image = new DrawingImage(drawing);
        image.Freeze();
        PairQr.Source = image;
        PairExpiry.Text = $"Scan or copy this one-time link. It expires at {DateTimeOffset.FromUnixTimeMilliseconds(pairing.ExpiresAtMs).ToLocalTime():t}.";
        _pairing = pairing;
        _pairTimer.Interval = TimeSpan.FromMilliseconds(pairing.ExpiresAtMs - now);
        _pairTimer.Start();
        PairResult.Visibility = Visibility.Visible;
    });

    private void CopyPair_Click(object s, RoutedEventArgs e)
    {
        if (_pairing is not { } pairing || pairing.ExpiresAtMs <= DateTimeOffset.UtcNow.ToUnixTimeMilliseconds())
        {
            ClearPairing();
            return;
        }
        if (ConcealedClipboard.SetSecret(pairing.Uri))
        {
            Vm.ErrorMessage = null;
            Vm.InfoMessage = "Pairing link copied.";
        }
        else Vm.ErrorMessage = "Could not copy the pairing link securely.";
    }

    private async void Revoke_Click(object s, RoutedEventArgs e)
    {
        if (((Button)s).DataContext is RegisteredDevice device && device.CanRevoke &&
            MessageBox.Show(this, $"Revoke vault access for {device.Name}?", "Revoke Device", MessageBoxButton.OKCancel, MessageBoxImage.Warning) == MessageBoxResult.OK)
            await UpdateConnectionsAsync(() => _browser.RevokeDeviceAsync(device));
    }

    private async void AddFolder_Click(object s, RoutedEventArgs e)
    {
        var picker = new OpenFolderDialog { Title = "Choose a local folder to sync" };
        if (picker.ShowDialog(this) != true || _closed) return;
        var remote = InputDialog.Ask(this, "Add Folder Sync", "Existing vault folder path (for example, /Documents or / for the root)", "/");
        if (remote == null || _closed) return;
        if (!remote.TrimStart().StartsWith('/')) { Vm.ErrorMessage = "Enter a vault path beginning with /."; return; }
        var interval = InputDialog.Ask(this, "Sync Interval", "Run every (seconds)", "10");
        if (interval == null) return;
        if (!ulong.TryParse(interval, out var seconds) || seconds is 0 or > long.MaxValue)
        {
            Vm.ErrorMessage = "Enter a positive sync interval in seconds.";
            return;
        }
        await UpdateConnectionsAsync(() => _browser.AddSyncFolderAsync(picker.FolderName, remote.Trim(), seconds));
    }

    private async void RunFolder_Click(object s, RoutedEventArgs e) =>
        await WithFolderAsync(s, _browser.RunSyncFolderAsync);
    private async void ToggleFolder_Click(object s, RoutedEventArgs e) =>
        await WithFolderAsync(s, _browser.ToggleSyncFolderAsync);
    private async void RemoveFolder_Click(object s, RoutedEventArgs e) =>
        await WithFolderAsync(s, _browser.RemoveSyncFolderAsync);
    private Task WithFolderAsync(object sender, Func<SyncFolder, Task<bool>> action) =>
        ((Button)sender).DataContext is SyncFolder folder ? UpdateConnectionsAsync(() => action(folder)) : Task.CompletedTask;

    private void Theme_Changed(object s, SelectionChangedEventArgs e)
    {
        if (IsLoaded && ThemeBox.SelectedItem is string t)
            ThemePalette.Apply(t);
    }

    private void Mode_Changed(object s, RoutedEventArgs e)
    {
        if (DriveBox == null || FolderRow == null) return;
        var folder = FolderMode.IsChecked == true;
        DriveBox.Visibility = folder ? Visibility.Collapsed : Visibility.Visible;
        FolderRow.Visibility = folder ? Visibility.Visible : Visibility.Collapsed;
    }

    private void ChooseFolder_Click(object s, RoutedEventArgs e)
    {
        var d = new OpenFolderDialog { Title = "Mount the vault inside this folder" };
        if (d.ShowDialog(this) == true) FolderPath.Text = Path.Combine(d.FolderName, "Ssync");
    }

    private bool StoreMount()
    {
        if (FolderMode.IsChecked == true)
        {
            if (string.IsNullOrWhiteSpace(FolderPath.Text) || !Path.IsPathFullyQualified(FolderPath.Text)) { Vm.ErrorMessage = "Choose a folder."; return false; }
            P.MountMode = "folder";
            P.MountPath = FolderPath.Text;
        }
        else
        {
            if (DriveBox.SelectedItem is not string d) { Vm.ErrorMessage = "Choose a drive letter."; return false; }
            P.MountMode = "drive";
            P.MountPath = d;
        }
        return true;
    }

    private async void ApplyMount_Click(object s, RoutedEventArgs e)
    {
        if (!StoreMount() || !Save()) return;
        if (Vm.IsMounted && !await Vm.ToggleMountAsync()) return;
        if (Vm.Screen == AppScreen.Dashboard) await Vm.ToggleMountAsync();
    }

    private bool Save()
    {
        if (IdleBox.SelectedIndex >= 0) P.IdleTimeoutMinutes = AppPreferences.IdleChoices[IdleBox.SelectedIndex];
        if (ThemeBox.SelectedItem is string t)
        {
            P.Theme = t;
            ThemePalette.Apply(t);
        }
        if (!P.RememberWithWindowsHello)
        {
            try { App.Current.KeyStore.Delete(); }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
        }
        else if (!WindowsHelloKey.IsSupported())
        {
            // Refuse enrollment on unsupported devices instead of leaving a dead toggle behind.
            P.RememberWithWindowsHello = false;
            Vm.ErrorMessage = "Windows Hello isn't available on this device.";
            return false;
        }
        try { P.Save(); }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { Vm.ErrorMessage = "Couldn't save settings."; return false; }
        foreach (Window w in Application.Current.Windows) App.Shield(w);
        return true;
    }

    private void Save_Click(object s, RoutedEventArgs e) { if (StoreMount() && Save()) Vm.InfoMessage = "Settings saved."; }

    private async void Reserve_Click(object s, RoutedEventArgs e)
    {
        if (!double.TryParse(ReserveBox.Text, NumberStyles.Float, CultureInfo.CurrentCulture, out var gb) || gb < 0 || gb > 1_000_000)
        {
            Vm.ErrorMessage = "Enter a size in GB.";
            return;
        }
        P.SpaceReserveBytes = (ulong)(gb * (1UL << 30));
        await Vm.ApplySpaceReserveAsync();
    }

    private async void VersionLimit_Click(object s, RoutedEventArgs e)
    {
        if (!uint.TryParse(VersionLimitBox.Text, NumberStyles.Integer, CultureInfo.InvariantCulture, out var limit) || limit is < 1 or > 50)
        {
            Vm.ErrorMessage = "Enter a version limit between 1 and 50.";
            return;
        }
        await Vm.ApplyVersionHistoryLimitAsync(limit);
    }

    private static string? Take(PasswordBox b)
    {
        var v = b.Password;
        b.Clear();
        return v.Length == 0 ? null : v;
    }

    private async void ChangePw_Click(object s, RoutedEventArgs e)
    {
        var vm = Vm;
        var password = Take(NewPw) ?? "";
        var confirm = Take(NewPw2) ?? "";
        if (await MainWindow.PasswordAvailableAsync(vm, password) && IsLoaded && vm == Vm && vm.Screen == AppScreen.Dashboard)
            await vm.ChangePasswordAsync(Take(CurPw), Take(CurKey), password, confirm);
    }

    private async void Rotate_Click(object s, RoutedEventArgs e)
    {
        NewPw.Clear();
        NewPw2.Clear();
        if (await Vm.RotateRecoveryKeyAsync(Take(CurPw), Take(CurKey)))
        {
            App.Current.ShowMain();
            Close();
        }
    }

    private async void Reset_Click(object s, RoutedEventArgs e)
    {
        if (MessageBox.Show(this, "Remove this PC's vault configuration, cache and remembered key? Your vault on the server is not deleted.",
                "Reset Ssync", MessageBoxButton.OKCancel, MessageBoxImage.Warning) != MessageBoxResult.OK) return;
        App.Current.Wipe();
        if (await Vm.ResetAsync()) { App.Current.ShowMain(); Close(); }
    }

    protected override void OnClosed(EventArgs e)
    {
        _closed = true;
        _client.EventReceived -= OnDaemonEvent;
        App.Current.WipeRequested -= ClearPairing;
        ClearPairing();
        Vm.PropertyChanged -= OnVmChanged;
        foreach (var b in new[] { CurPw, CurKey, NewPw, NewPw2 }) b.Clear();
        ConcealedClipboard.ClearIfOurs();
        base.OnClosed(e);
    }
}
