using System.IO;
using System.Windows;
using SsyncWinApp.Platform;
using SsyncWinCore;

namespace SsyncWinApp;

public partial class App : Application
{
    public static new App Current => (App)Application.Current;
    public DaemonClient Client { get; private set; } = null!;
    public VaultViewModel Vault { get; private set; } = null!;
    public VaultBrowserViewModel Browser { get; private set; } = null!;
    private AutoLockController _autoLock = null!;
    private Win32SessionMonitor? _session;
    private TrayIconManager? _tray;
    private MainWindow? _main;
    private bool _exiting;
    private bool _switching;
    public HostProfile Host { get; private set; } = HostProfile.Default;
    public DpapiSessionKeyStore KeyStore { get; private set; } = null!;
    private long _lockEpoch;
    public bool Switching => _switching;

    /// Raised synchronously before any lock/exit RPC so views drop plaintext (previews, players, PDF pages) first.
    public event Action? WipeRequested;

    protected override async void OnStartup(StartupEventArgs e)
    {
        base.OnStartup(e);
        var exe = ProcessDaemonTransport.Locate();
        if (exe == null)
        {
            MessageBox.Show("The Ssync helper (ssync-win-daemon.exe) is missing. Reinstall Ssync.", "Ssync", MessageBoxButton.OK, MessageBoxImage.Error);
            Shutdown(1);
            return;
        }
        try
        {
            HostProfile.Default.Prepare();
            File.Delete(Path.Combine(Path.GetDirectoryName(AppPreferences.DefaultPath)!, "hosts.json"));
            Bind(HostProfile.Default, NewClient(exe, HostProfile.Default));
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            MessageBox.Show("Unable to open local settings.", "sSync");
            Shutdown(1);
            return;
        }
        _tray = new TrayIconManager("sSync", ShowMain, new()
        {
            ("Open Ssync", ShowMain),
            ("Browse Vault", ShowBrowser),
            ("Mount / Unmount", () => { if (!_switching && Vault.Screen == AppScreen.Dashboard) _ = Vault.ToggleMountAsync(); }),
            ("Sync Now", () => { if (!_switching && Vault.Screen == AppScreen.Dashboard) _ = Vault.SyncNowAsync(); }),
            ("-", () => { }),
            ("Lock", () => _ = LockAsync(false)),
            ("Lock && Require Password", () => _ = LockAsync(true)),
            ("Settings", ShowSettings),
            ("-", () => { }),
            ("Quit Ssync", () => _ = ExitAsync()),
        });

        _main = new MainWindow();
        _main.Show();
        try
        {
            await Client.StartAsync();
            await Vault.RefreshAsync();
        }
        catch (Exception ex) when (ex is IOException or InvalidOperationException or System.ComponentModel.Win32Exception)
        {
            Vault.ErrorMessage = VaultViewModel.UserMessage(DaemonErrorCodes.Transport);
        }
    }

    private DaemonClient NewClient(string exe, HostProfile host) => new(new ProcessDaemonTransport(exe, host.StatePath),
        new System.Windows.Threading.DispatcherSynchronizationContext(Dispatcher));

    private void Bind(HostProfile host, DaemonClient client)
    {
        _session?.Dispose();
        Host = host;
        var prefs = AppPreferences.Load(Host.PreferencesPath);
        ThemePalette.Apply(prefs.Theme);
        Client = client;
        if (Host != HostProfile.Default || HostProfile.HasAdditionalVault()) prefs.RememberWithWindowsHello = false;
        KeyStore = new DpapiSessionKeyStore(Host.HelloPath, Host.HelloName);
        Vault = new VaultViewModel(Client, prefs, KeyStore);
        Browser = new VaultBrowserViewModel(Client);
        Vault.Locked += Wipe;
        var bound = Vault;
        Vault.PropertyChanged += (_, a) =>
        {
            if (a.PropertyName is nameof(VaultViewModel.Screen) or nameof(VaultViewModel.Status)) Dispatcher.Invoke(() => { if (Vault == bound) UpdateLockState(); });
        };

        _autoLock = new AutoLockController(prefs);
        _autoLock.LockRequested += r => Dispatcher.Invoke(() => _ = LockAsync(r == LockReason.Exit));
        _session = new Win32SessionMonitor(_autoLock);
    }

    private void UpdateLockState()
    {
        _autoLock.IsUnlocked = _switching || Vault.Screen == AppScreen.Dashboard;
        var s = Vault.Status;
        _tray?.SetTooltip(s == null ? "sSync" : $"sSync — {s.VaultState}{(s.Mounted ? " · mounted" : "")}{(s.Syncing ? " · syncing" : "")}");
        if (Vault.Screen != AppScreen.Dashboard) Wipe();
        if (Vault.Screen == AppScreen.Locked) _main?.ClearInputs();
    }

    /// Synchronous plaintext wipe: browser caches, previews/players, concealed clipboard.
    public void Wipe()
    {
        WipeRequested?.Invoke();
        Browser?.WipeMemory();
        ConcealedClipboard.ClearIfOurs();
    }

    public async Task LockAsync(bool requirePassword)
    {
        _lockEpoch++;
        _main?.ClearInputs();
        Wipe();
        foreach (var w in Windows.OfType<Window>().Where(w => w is BrowserWindow or PreviewWindow or VersionHistoryWindow or SettingsWindow).ToList()) w.Close();
        await Vault.LockAsync(requirePassword);
        Vault.InfoMessage = null;
        Vault.ServerUrl = "";
    }

    public async Task RouteAsync(string? secret, bool recovery = false, bool setup = false)
    {
        if (_switching || _exiting || Vault.IsBusy || Vault.PendingRecoveryKey != null) return;
        if (setup && Vault.Screen != AppScreen.Dashboard) return;
        _switching = true;
        _autoLock.IsUnlocked = true;
        _main!.IsEnabled = false;
        var epoch = _lockEpoch;
        DaemonClient? candidate = null;
        HostProfile? createdTarget = null;
        try
        {
            var target = setup ? (createdTarget = new HostProfile(Guid.NewGuid())) : secret == null ? HostProfile.Default :
                await HostProfile.MatchAsync(recovery ? secret.Trim() : secret, recovery);
            if (epoch != _lockEpoch || _exiting) return;
            if (target == null) throw new InvalidDataException();
            if (target != Host)
            {
                var previousHost = Host;
                Wipe();
                foreach (var w in Windows.OfType<Window>().Where(w => w != _main).ToList()) w.Close();
                await Vault.LockAsync(false);
                var status = await Client.StatusAsync();
                if (epoch != _lockEpoch || _exiting) return;
                if (status.Mounted || status.VaultState is not ("locked" or "not_configured")) throw new InvalidDataException();
                target.Prepare();
                candidate = NewClient(ProcessDaemonTransport.Locate() ?? throw new IOException(), target);
                await candidate.StartAsync();
                var next = await candidate.StatusAsync();
                if (epoch != _lockEpoch || _exiting) return;
                if (next.Mounted || next.VaultState is not ("locked" or "not_configured") ||
                    (secret != null && next.VaultState != "locked")) throw new InvalidDataException();
                var previous = Client;
                Bind(target, candidate);
                candidate = null;
                createdTarget = null;
                _autoLock.IsUnlocked = true;
                _main.BindVault();
                await previous.DisposeAsync();
                previousHost.DeleteUnconfigured();
                if (epoch != _lockEpoch || _exiting) return;
                await Vault.RefreshAsync();
            }
            if (secret == null || epoch != _lockEpoch || _exiting) return;
            if (recovery)
            {
                Vault.RecoveryKeyInput = secret;
                await Vault.UnlockWithRecoveryKeyAsync();
            }
            else
            {
                Vault.Password = secret;
                await Vault.UnlockWithPasswordAsync();
            }
            if (epoch != _lockEpoch && !_exiting) await Vault.LockAsync(false);
        }
        catch (DaemonException de)
        {
            Vault.ErrorMessage = VaultViewModel.UserMessage(de.Code);
        }
        catch (Exception ex) when (ex is InvalidOperationException or IOException or InvalidDataException
            or System.ComponentModel.Win32Exception or UnauthorizedAccessException or OperationCanceledException)
        {
            Vault.ErrorMessage = "Unable to open the vault. Check your credentials and try again.";
        }
        finally
        {
            if (candidate != null) await candidate.DisposeAsync();
            createdTarget?.DeleteUnconfigured();
            _switching = false;
            _autoLock.IsUnlocked = Vault.Screen == AppScreen.Dashboard;
            _main.IsEnabled = true;
        }
    }

    public void ShowMain()
    {
        _main ??= new MainWindow();
        _main.Show();
        _main.Activate();
    }

    public void ShowBrowser()
    {
        if (_switching || Vault.Screen != AppScreen.Dashboard) { ShowMain(); return; }
        Reveal<BrowserWindow>(() => new BrowserWindow());
    }

    public void ShowSettings()
    {
        if (_switching || Vault.Screen != AppScreen.Dashboard) { ShowMain(); return; }
        Reveal<SettingsWindow>(() => new SettingsWindow());
    }

    private void Reveal<T>(Func<T> make) where T : Window
    {
        var w = Windows.OfType<T>().FirstOrDefault() ?? make();
        w.Show();
        w.Activate();
    }

    /// Capture shield for every window that can show vault content.
    public static void Shield(Window w) => Win32Security.ApplyCaptureShield(w, Current.Vault.Preferences.ExcludeFromScreenCapture);

    public async Task ExitAsync()
    {
        if (_exiting) return;
        _exiting = true;
        Wipe();
        foreach (var w in Windows.OfType<Window>().ToList()) w.Close();
        try { await Vault.LockAsync(false); await Client.ShutdownAsync(); }
        catch (DaemonException) { }
        await Client.DisposeAsync();
        _session?.Dispose();
        _tray?.Dispose();
        Shutdown();
    }

    protected override void OnSessionEnding(SessionEndingCancelEventArgs e)
    {
        Wipe();
        _autoLock.OnExit();
        base.OnSessionEnding(e);
    }

    protected override void OnExit(ExitEventArgs e)
    {
        Wipe();
        _session?.Dispose();
        _tray?.Dispose();
        base.OnExit(e);
    }
}
