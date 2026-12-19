using System.Globalization;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using Microsoft.Win32;
using SsyncWinApp.Platform;
using SsyncWinCore;

namespace SsyncWinApp;

public partial class SettingsWindow : Window
{
    private VaultViewModel Vm => App.Current.Vault;
    private AppPreferences P => Vm.Preferences;

    public SettingsWindow()
    {
        InitializeComponent();
        DataContext = Vm;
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
            Application.Current.ThemeMode = t switch { "Light" => ThemeMode.Light, "Dark" => ThemeMode.Dark, _ => ThemeMode.System };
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
        foreach (var b in new[] { CurPw, CurKey, NewPw, NewPw2 }) b.Clear();
        ConcealedClipboard.ClearIfOurs();
        base.OnClosed(e);
    }
}
