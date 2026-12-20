using System.IO;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Data;
using System.Windows.Media;
using Microsoft.Win32;
using SsyncWinCore;

namespace SsyncWinApp;

/// Modern card-styled Version History explorer for live, trashed, or permanently deleted vault nodes.
/// Supports in-memory revision preview (zeroed on close/lock), safe atomic export, and promoting a historical revision back to Head.
public sealed class VersionHistoryWindow : Window
{
    private readonly string _nodeId;
    private readonly string _nodeName;
    private readonly bool _isDir;
    private readonly long _generation;
    private readonly ListView _list;
    private readonly TextBlock _subtitle;
    private readonly Border _errorBanner;
    private readonly TextBlock _errorText;
    private bool _closed;

    private VaultBrowserViewModel Vm => App.Current.Browser;
    private VaultNodeVersion? Selected => _list.SelectedItem as VaultNodeVersion;

    public VersionHistoryWindow(string nodeId, string nodeName, bool isDir = false)
    {
        _nodeId = nodeId;
        _nodeName = nodeName;
        _isDir = isDir;
        _generation = Vm.Generation;
        Title = $"Version History — {nodeName}";
        Width = 820;
        Height = 520;
        MinWidth = 640;
        MinHeight = 380;
        WindowStartupLocation = WindowStartupLocation.CenterOwner;
        SetResourceReference(BackgroundProperty, "SurfaceWindowBrush");
        App.Shield(this);
        App.Current.WipeRequested += Wipe;
        Vm.PropertyChanged += OnVm;

        var res = Application.Current.Resources;
        var primaryStyle = (Style)res["PrimaryPillButtonStyle"];
        var secondaryStyle = (Style)res["SecondaryPillButtonStyle"];
        var cardStyle = (Style)res["CardBorderStyle"];

        // Header bar
        var titleBlock = new TextBlock
        {
            Text = nodeName,
            FontSize = 16,
            FontWeight = FontWeights.Bold,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        titleBlock.SetResourceReference(TextBlock.ForegroundProperty, "TextPrimaryBrush");

        _subtitle = new TextBlock
        {
            Text = "Loading historical revisions…",
            FontSize = 12,
            Margin = new Thickness(0, 2, 0, 0),
        };
        _subtitle.SetResourceReference(TextBlock.ForegroundProperty, "TextSecondaryBrush");

        var iconTile = new Border
        {
            Width = 38,
            Height = 38,
            CornerRadius = new CornerRadius(10),
            Margin = new Thickness(0, 0, 12, 0),
            Child = new TextBlock
            {
                FontFamily = new FontFamily("Segoe MDL2 Assets"),
                Text = "\uE81C",
                FontSize = 17,
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Center,
            },
        };
        iconTile.SetResourceReference(Border.BackgroundProperty, "AccentSoftBrush");
        ((TextBlock)iconTile.Child).SetResourceReference(TextBlock.ForegroundProperty, "AccentBrandBrush");

        var headerLeft = new StackPanel { Orientation = Orientation.Horizontal };
        headerLeft.Children.Add(iconTile);
        headerLeft.Children.Add(new StackPanel { VerticalAlignment = VerticalAlignment.Center, Children = { titleBlock, _subtitle } });

        var bar = new WrapPanel { VerticalAlignment = VerticalAlignment.Center };
        var refreshBtn = new Button { Content = "Refresh", Style = secondaryStyle, Margin = new Thickness(0, 0, 6, 0) };
        var previewBtn = new Button { Content = "Preview", Style = secondaryStyle, Margin = new Thickness(0, 0, 6, 0), IsEnabled = !_isDir };
        var exportBtn = new Button { Content = "Export…", Style = secondaryStyle, Margin = new Thickness(0, 0, 6, 0), IsEnabled = !_isDir };
        var restoreBtn = new Button { Content = "Restore as Current", Style = primaryStyle, Margin = new Thickness(0, 0, 8, 0) };
        var closeBtn = new Button { Content = "Close", Style = secondaryStyle, IsCancel = true };

        refreshBtn.Click += async (_, _) => await ReloadAsync();
        previewBtn.Click += async (_, _) => await PreviewSelectedAsync();
        exportBtn.Click += async (_, _) => await ExportSelectedAsync();
        restoreBtn.Click += async (_, _) => await RestoreSelectedAsync();
        closeBtn.Click += (_, _) => Close();

        foreach (var b in new UIElement[] { refreshBtn, previewBtn, exportBtn, restoreBtn, closeBtn })
            bar.Children.Add(b);

        var headerDock = new DockPanel();
        DockPanel.SetDock(bar, Dock.Right);
        headerDock.Children.Add(bar);
        headerDock.Children.Add(headerLeft);

        var headerCard = new Border { Style = cardStyle, Padding = new Thickness(14, 12, 14, 12), Margin = new Thickness(0, 0, 0, 12), Child = headerDock };

        var grid = new GridView();
        grid.Columns.Add(new GridViewColumn { Header = "Revision", Width = 125, DisplayMemberBinding = new Binding(nameof(VaultNodeVersion.StatusBadge)) });
        grid.Columns.Add(new GridViewColumn { Header = "Filename", Width = 200, DisplayMemberBinding = new Binding(nameof(VaultNodeVersion.Name)) });
        grid.Columns.Add(new GridViewColumn { Header = "Size", Width = 100, DisplayMemberBinding = new Binding(nameof(VaultNodeVersion.FormattedSize)) });
        grid.Columns.Add(new GridViewColumn { Header = "Saved", Width = 155, DisplayMemberBinding = new Binding(nameof(VaultNodeVersion.TimestampDisplay)) });
        grid.Columns.Add(new GridViewColumn { Header = "Device", Width = 130, DisplayMemberBinding = new Binding(nameof(VaultNodeVersion.DeviceName)) });
        grid.Columns.Add(new GridViewColumn { Header = "Op", Width = 65, DisplayMemberBinding = new Binding(nameof(VaultNodeVersion.SourceOp)) });

        _list = new ListView
        {
            ItemsSource = Vm.NodeVersions,
            SelectionMode = SelectionMode.Single,
            BorderThickness = new Thickness(0),
            Background = Brushes.Transparent,
            View = grid,
        };
        _list.MouseDoubleClick += async (_, _) =>
        {
            if (!_isDir && Selected != null) await PreviewSelectedAsync();
        };

        var listCard = new Border { Style = cardStyle, Padding = new Thickness(6), Child = _list };

        _errorText = new TextBlock { TextWrapping = TextWrapping.Wrap, FontSize = 12.5, FontWeight = FontWeights.Medium };
        _errorText.SetResourceReference(TextBlock.ForegroundProperty, "DangerBrush");
        _errorBanner = new Border
        {
            Visibility = Visibility.Collapsed,
            CornerRadius = new CornerRadius(10),
            BorderThickness = new Thickness(1),
            Padding = new Thickness(12, 8, 12, 8),
            Margin = new Thickness(0, 10, 0, 0),
            Child = _errorText,
        };
        _errorBanner.SetResourceReference(Border.BackgroundProperty, "DangerSoftBrush");
        _errorBanner.SetResourceReference(Border.BorderBrushProperty, "DangerBorderBrush");

        var root = new DockPanel { Margin = new Thickness(16) };
        DockPanel.SetDock(headerCard, Dock.Top);
        DockPanel.SetDock(_errorBanner, Dock.Bottom);
        root.Children.Add(headerCard);
        root.Children.Add(_errorBanner);
        root.Children.Add(listCard);
        Content = root;

        Loaded += async (_, _) => await ReloadAsync();
    }

    private void OnVm(object? sender, System.ComponentModel.PropertyChangedEventArgs e)
    {
        if (_closed) return;
        Dispatcher.Invoke(() =>
        {
            if (Vm.Generation != _generation) { Wipe(); return; }
            if (e.PropertyName == nameof(VaultBrowserViewModel.ErrorMessage))
            {
                _errorText.Text = Vm.ErrorMessage ?? "";
                _errorBanner.Visibility = string.IsNullOrEmpty(Vm.ErrorMessage) ? Visibility.Collapsed : Visibility.Visible;
            }
            else if (e.PropertyName == nameof(VaultBrowserViewModel.VersionHistoryLimit))
            {
                _subtitle.Text = $"Keeping up to {Vm.VersionHistoryLimit} historical revisions · Double-click a revision to preview";
            }
        });
    }

    private async Task ReloadAsync()
    {
        if (await Vm.LoadNodeVersionsAsync(_nodeId))
        {
            _subtitle.Text = $"{Vm.NodeVersions.Count} revision(s) · Retention limit: {Vm.VersionHistoryLimit}";
            if (_list.SelectedItem == null && Vm.NodeVersions.Count > 0) _list.SelectedIndex = 0;
        }
    }

    private async Task PreviewSelectedAsync()
    {
        if (Selected is not { } v || v.IsDir) return;
        if (await Vm.OpenVersionPreviewAsync(_nodeId, _nodeName, v) && Vm.VersionPreview is { } p)
        {
            new PreviewWindow(p) { Owner = this, Title = $"{_nodeName} — {v.StatusBadge}" }.Show();
        }
    }

    private async Task ExportSelectedAsync()
    {
        if (Selected is not { } v || v.IsDir) return;
        var baseName = string.IsNullOrEmpty(v.Name) ? _nodeName : v.Name;
        var ext = Path.GetExtension(baseName);
        var stem = Path.GetFileNameWithoutExtension(baseName);
        var suggested = $"{stem}.v{v.VersionSeq}{ext}";
        var d = new SaveFileDialog
        {
            Title = "Export decrypted version to",
            FileName = suggested,
            OverwritePrompt = true,
        };
        if (d.ShowDialog(this) == true)
            await Vm.ExportNodeVersionAsync(_nodeId, v.VersionSeq, d.FileName);
    }

    private async Task RestoreSelectedAsync()
    {
        if (Selected is not { } v) return;
        if (v.IsCurrentHead && v.Lifecycle == "live")
        {
            MessageBox.Show(this, "This revision is already the current live version.", "Restore version", MessageBoxButton.OK, MessageBoxImage.Information);
            return;
        }
        var prompt = v.Lifecycle == "live"
            ? $"Promote revision v{v.VersionSeq} of '{_nodeName}' to be the new current version?"
            : $"Restore '{_nodeName}' (revision v{v.VersionSeq}) back into the vault?";
        if (MessageBox.Show(this, prompt, "Restore version", MessageBoxButton.OKCancel, MessageBoxImage.Question) == MessageBoxResult.OK)
        {
            await Vm.RestoreNodeVersionAsync(_nodeId, v.VersionSeq);
        }
    }

    private void Wipe()
    {
        var wasOpen = !_closed;
        Release();
        if (wasOpen) Close();
    }

    private void Release()
    {
        if (_closed) return;
        _closed = true;
        App.Current.WipeRequested -= Wipe;
        Vm.PropertyChanged -= OnVm;
        Vm.CloseVersionPreview();
        Vm.NodeVersions.Clear();
    }

    protected override void OnClosed(EventArgs e)
    {
        Release();
        base.OnClosed(e);
    }
}
