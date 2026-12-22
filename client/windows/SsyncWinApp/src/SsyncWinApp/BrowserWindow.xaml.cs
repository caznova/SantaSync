using System.Collections.Specialized;
using System.IO;
using System.Security.Cryptography;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Data;
using System.Windows.Input;
using System.Windows.Media;
using Microsoft.Win32;
using SsyncWinCore;

namespace SsyncWinApp;

public partial class BrowserWindow : Window
{
    private VaultBrowserViewModel Vm => App.Current.Browser;
    private VaultViewModel VaultVm => App.Current.Vault;
    private bool _inspectorEnabled = true;
    private bool _syncingListGrid;

    public BrowserWindow()
    {
        InitializeComponent();
        DataContext = Vm;
        App.Shield(this);
        SortBox.ItemsSource = Enum.GetValues<SortKey>();
        SortBox.SelectedItem = Vm.Sort;

        Vm.PropertyChanged += OnVm;
        Vm.Items.CollectionChanged += OnItemsChanged;
        Vm.Transfers.CollectionChanged += OnTransfersChanged;
        VaultVm.PropertyChanged += OnVaultVm;
        App.Current.WipeRequested += ClearImages;

        Drop += async (_, e) =>
        {
            if (e.Data.GetData(DataFormats.FileDrop) is string[] p) await UploadAsync(p);
        };
        Loaded += async (_, _) =>
        {
            UpdateViewModeVisuals();
            UpdateSidebarTelemetry();
            await Vm.RefreshAsync();
            UpdateFilesChrome();
        };
    }

    private void OnItemsChanged(object? sender, NotifyCollectionChangedEventArgs e) =>
        Dispatcher.Invoke(UpdateFilesChrome);

    private void OnTransfersChanged(object? sender, NotifyCollectionChangedEventArgs e) =>
        Dispatcher.Invoke(UpdateSidebarTelemetry);

    private void OnVaultVm(object? sender, System.ComponentModel.PropertyChangedEventArgs e)
    {
        if (e.PropertyName == nameof(VaultViewModel.Status))
            Dispatcher.Invoke(UpdateSidebarTelemetry);
    }

    private void OnVm(object? s, System.ComponentModel.PropertyChangedEventArgs e) => Dispatcher.Invoke(() =>
    {
        if (e.PropertyName is nameof(VaultBrowserViewModel.ServerInfo) or nameof(VaultBrowserViewModel.GcInfo))
            InfoBox.Text = $"{Vm.ServerInfo}\n{Vm.GcInfo}".Trim();
        else if (e.PropertyName == nameof(VaultBrowserViewModel.ErrorMessage))
            BrowserErrorBanner.Visibility = string.IsNullOrEmpty(Vm.ErrorMessage) ? Visibility.Collapsed : Visibility.Visible;
        else if (e.PropertyName == nameof(VaultBrowserViewModel.TotalItems))
            UpdateFilesChrome();
        else if (e.PropertyName == nameof(VaultBrowserViewModel.IsGridView))
            UpdateViewModeVisuals();
    });

    protected override void OnClosed(EventArgs e)
    {
        App.Current.WipeRequested -= ClearImages;
        ClearImages();
        Vm.PropertyChanged -= OnVm;
        Vm.Items.CollectionChanged -= OnItemsChanged;
        Vm.Transfers.CollectionChanged -= OnTransfersChanged;
        VaultVm.PropertyChanged -= OnVaultVm;
        Vm.ClosePreview();
        Vm.ClearThumbnails();
        base.OnClosed(e);
    }

    private void UpdateSidebarTelemetry()
    {
        SidebarLastSync.Text = $"Last sync time: {VaultVm.LastSyncTime}";
        var st = VaultVm.Status;
        if (st != null)
        {
            SidebarStatusSub.Text = st.Mounted ? $"Mounted at {st.MountPath}" : (st.Syncing ? "Syncing…" : "Unlocked");
            var pins = st.PinCount ?? 0;
            NavPinBadge.Visibility = pins > 0 ? Visibility.Visible : Visibility.Collapsed;
            NavPinBadgeText.Text = pins.ToString();

            var trash = st.TrashCount ?? 0;
            NavTrashBadge.Visibility = trash > 0 ? Visibility.Visible : Visibility.Collapsed;
            NavTrashBadgeText.Text = trash.ToString();

            if (st.Storage is { } sp)
            {
                var totalLocal = sp.PinnedBytes + sp.CacheBytes + sp.ThumbBytes + sp.IndexBytes;
                SidebarStorageText.Text = $"{VaultBrowserViewModel.FormatBytes(totalLocal)} cached · {VaultBrowserViewModel.FormatBytes(sp.PinnedBytes)} pinned";
            }
        }
        var activeJobs = Vm.Transfers.Count(j => j.State is not ("done" or "cancelled"));
        NavTransferBadge.Visibility = activeJobs > 0 ? Visibility.Visible : Visibility.Collapsed;
        NavTransferBadgeText.Text = activeJobs.ToString();
    }

    private void UpdateFilesChrome()
    {
        var empty = Vm.Items.Count == 0;
        FilesEmptyState.Visibility = empty ? Visibility.Visible : Visibility.Collapsed;
        FileList.Visibility = !empty && !Vm.IsGridView ? Visibility.Visible : Visibility.Collapsed;
        FileGrid.Visibility = !empty && Vm.IsGridView ? Visibility.Visible : Visibility.Collapsed;

        var selCount = Vm.SelectedIds.Count;
        var baseCount = Vm.TotalItems > (ulong)Vm.Items.Count
            ? $"Showing {Vm.Items.Count} of {Vm.TotalItems} items"
            : $"{Vm.Items.Count} item{(Vm.Items.Count == 1 ? "" : "s")}";
        FilesFooterText.Text = selCount > 0 ? $"{baseCount} · {selCount} selected" : baseCount;
        UpdateInspector();
    }

    private void UpdateViewModeVisuals()
    {
        var res = Application.Current.Resources;
        var activeBg = (Brush)res["AccentSoftBrush"];
        var normalBg = (Brush)res["SurfaceCardBrush"];
        ListViewBtn.Background = !Vm.IsGridView ? activeBg : normalBg;
        GridViewBtn.Background = Vm.IsGridView ? activeBg : normalBg;
        UpdateFilesChrome();
    }

    private async void UpdateInspector()
    {
        var showPane = _inspectorEnabled && Vm.Pane is BrowserPane.Files or BrowserPane.Search && ActiveSelected.Any();
        InspectorPanel.Visibility = showPane ? Visibility.Visible : Visibility.Collapsed;
        if (!showPane)
        {
            InspectorThumb.Source = null;
            return;
        }

        var list = ActiveSelected.ToList();
        if (list.Count > 1)
        {
            InspectorThumb.Source = null;
            InspectorGlyph.Text = "\uE762";
            InspectorTitle.Text = $"{list.Count} items selected";
            var totalSize = list.Where(x => !x.IsDir).Aggregate(0UL, (a, b) => a + b.Size);
            InspectorKind.Text = "Multiple selection";
            InspectorSize.Text = VaultBrowserViewModel.FormatBytes(totalSize);
            InspectorModified.Text = "—";
            InspectorOffline.Text = $"{list.Count(x => x.IsPinned)} pinned";
            return;
        }

        var node = list[0];
        InspectorTitle.Text = node.Title;
        InspectorKind.Text = node.KindLabel;
        InspectorSize.Text = node.FormattedSize;
        InspectorModified.Text = node.ModifiedDisplay;
        InspectorOffline.Text = node.IsPinned ? "Pinned offline" : (node.IsLocalAvailable ? node.LocalBadge : "On demand");
        InspectorGlyph.Text = node.TypeGlyph;
        InspectorThumb.Source = null;

        if (!node.IsDir && node.HasThumb)
        {
            var gen = Vm.Generation;
            var bytes = await Vm.GetThumbnailAsync(node);
            if (bytes != null && gen == Vm.Generation && ActiveSelected.FirstOrDefault()?.Id == node.Id)
            {
                try { InspectorThumb.Source = PreviewWindow.DecodeInMemory(bytes, maxDecodeDimension: 240); }
                catch { }
            }
        }
    }

    private IEnumerable<VaultNode> ActiveSelected =>
        Vm.Pane == BrowserPane.Search ? SearchList.SelectedItems.Cast<VaultNode>() :
        Vm.Pane == BrowserPane.Files ? (Vm.IsGridView ? FileGrid.SelectedItems.Cast<VaultNode>() : FileList.SelectedItems.Cast<VaultNode>()) :
        Enumerable.Empty<VaultNode>();

    private void SyncSelectionFromActivePane()
    {
        Vm.ClearSelection();
        foreach (var n in ActiveSelected) Vm.ToggleSelection(n.Id);
        UpdateFilesChrome();
    }

    private void List_SelectionChanged(object s, SelectionChangedEventArgs e)
    {
        if (_syncingListGrid || Vm.Pane != BrowserPane.Files || Vm.IsGridView) return;
        _syncingListGrid = true;
        try
        {
            FileGrid.SelectedItems.Clear();
            foreach (var item in FileList.SelectedItems) FileGrid.SelectedItems.Add(item);
        }
        finally { _syncingListGrid = false; }
        SyncSelectionFromActivePane();
    }

    private void Grid_SelectionChanged(object s, SelectionChangedEventArgs e)
    {
        if (_syncingListGrid || Vm.Pane != BrowserPane.Files || !Vm.IsGridView) return;
        _syncingListGrid = true;
        try
        {
            FileList.SelectedItems.Clear();
            foreach (var item in FileGrid.SelectedItems) FileList.SelectedItems.Add(item);
        }
        finally { _syncingListGrid = false; }
        SyncSelectionFromActivePane();
    }

    private void SearchList_SelectionChanged(object s, SelectionChangedEventArgs e)
    {
        if (Vm.Pane == BrowserPane.Search) SyncSelectionFromActivePane();
    }

    private void ActivatePane(BrowserPane pane)
    {
        Vm.Pane = pane;
        FilesPaneView.Visibility = pane == BrowserPane.Files ? Visibility.Visible : Visibility.Collapsed;
        SearchPaneView.Visibility = pane == BrowserPane.Search ? Visibility.Visible : Visibility.Collapsed;
        PinsPaneView.Visibility = pane == BrowserPane.Pins ? Visibility.Visible : Visibility.Collapsed;
        TrashPaneView.Visibility = pane == BrowserPane.Trash ? Visibility.Visible : Visibility.Collapsed;
        TransfersPaneView.Visibility = pane == BrowserPane.Transfers ? Visibility.Visible : Visibility.Collapsed;
        StoragePaneView.Visibility = pane == BrowserPane.Storage ? Visibility.Visible : Visibility.Collapsed;
        SyncSelectionFromActivePane();
    }

    private async void Nav_Checked(object sender, RoutedEventArgs e)
    {
        if (!IsLoaded) return;
        if (ReferenceEquals(sender, NavFiles)) { ActivatePane(BrowserPane.Files); await Vm.RefreshAsync(); }
        else if (ReferenceEquals(sender, NavSearch)) ActivatePane(BrowserPane.Search);
        else if (ReferenceEquals(sender, NavPins)) { ActivatePane(BrowserPane.Pins); await Vm.RefreshPinsAsync(); }
        else if (ReferenceEquals(sender, NavTrash)) { ActivatePane(BrowserPane.Trash); await Vm.RefreshTrashAsync(); }
        else if (ReferenceEquals(sender, NavTransfers)) { ActivatePane(BrowserPane.Transfers); await Vm.RefreshTransfersAsync(); }
        else if (ReferenceEquals(sender, NavStorage)) { ActivatePane(BrowserPane.Storage); await Vm.RefreshGcPendingAsync(); }
    }

    private async Task OpenNodeAsync(VaultNode n)
    {
        if (n.IsDir)
        {
            NavFiles.IsChecked = true;
            ActivatePane(BrowserPane.Files);
            await Vm.OpenFolderAsync(n.Id);
            return;
        }
        if (await Vm.OpenPreviewAsync(n) && Vm.Preview is { } p)
            new PreviewWindow(p) { Owner = this }.Show();
    }

    private async void Open_Click(object s, MouseButtonEventArgs e)
    {
        if (((ListView)s).SelectedItem is VaultNode n) await OpenNodeAsync(n);
    }

    private async void Grid_DoubleClick(object s, MouseButtonEventArgs e)
    {
        if (FileGrid.SelectedItem is VaultNode n) await OpenNodeAsync(n);
    }

    private async void InspectorOpen_Click(object s, RoutedEventArgs e)
    {
        if (ActiveSelected.FirstOrDefault() is { } n) await OpenNodeAsync(n);
    }

    private async void SearchOpen_Click(object s, RoutedEventArgs e)
    {
        if (SearchList.SelectedItem is VaultNode n) await OpenNodeAsync(n);
    }

    private async void SearchReveal_Click(object s, RoutedEventArgs e)
    {
        if (SearchList.SelectedItem is not VaultNode n) return;
        NavFiles.IsChecked = true;
        ActivatePane(BrowserPane.Files);
        if (await Vm.OpenContainingFolderAsync(n))
        {
            var match = Vm.Items.FirstOrDefault(i => i.Id == n.Id);
            if (match != null)
            {
                FileList.SelectedItem = match;
                FileGrid.SelectedItem = match;
                FileList.ScrollIntoView(match);
            }
        }
    }

    private async void List_KeyDown(object s, KeyEventArgs e)
    {
        if (Vm.IsBusy) return;
        if (e.Key == Key.Enter && ActiveSelected.FirstOrDefault() is { } n) await OpenNodeAsync(n);
        else if (e.Key == Key.Back) await Vm.GoBackAsync();
        else if (e.Key == Key.Delete) Delete_Click(s, e);
        else if (e.Key == Key.F2) Rename_Click(s, e);
        else if (e.Key == Key.X && Keyboard.Modifiers == ModifierKeys.Control) Vm.CutSelection();
        else if (e.Key == Key.V && Keyboard.Modifiers == ModifierKeys.Control) await Vm.PasteAsync();
    }

    private async void SearchList_KeyDown(object s, KeyEventArgs e)
    {
        if (Vm.IsBusy) return;
        if (e.Key == Key.Enter && SearchList.SelectedItem is VaultNode n) await OpenNodeAsync(n);
        else if (e.Key == Key.Delete) Delete_Click(s, e);
    }

    private void ListView_Click(object s, RoutedEventArgs e) => Vm.IsGridView = false;
    private void GridView_Click(object s, RoutedEventArgs e) => Vm.IsGridView = true;
    private void ToggleInspector_Click(object s, RoutedEventArgs e) { _inspectorEnabled = !_inspectorEnabled; UpdateInspector(); }
    private void DismissError_Click(object s, RoutedEventArgs e) => Vm.ErrorMessage = null;
    private void OpenSettings_Click(object s, RoutedEventArgs e) => App.Current.ShowSettings();
    private async void LockVault_Click(object s, RoutedEventArgs e) => await App.Current.LockAsync(false);

    private readonly SemaphoreSlim _thumbSlots = new(3);

    private void Group_Click(object sender, RoutedEventArgs e)
    {
        var view = CollectionViewSource.GetDefaultView(FileList.ItemsSource);
        using (view.DeferRefresh())
        {
            view.GroupDescriptions.Clear();
            if (((CheckBox)sender).IsChecked == true)
                view.GroupDescriptions.Add(new PropertyGroupDescription(nameof(VaultNode.DayGroup)));
        }
    }

    private readonly HashSet<Image> _images = new();
    private readonly HashSet<byte[]> _pendingImages = new();

    private void ClearImages()
    {
        InspectorThumb.Source = null;
        foreach (var image in _images) image.Source = null;
        foreach (var bytes in _pendingImages) CryptographicOperations.ZeroMemory(bytes);
        _images.Clear();
        _pendingImages.Clear();
    }

    private void Thumb_Unloaded(object sender, RoutedEventArgs e)
    {
        var image = (Image)sender;
        _images.Remove(image);
        image.Source = null;
    }

    private async void Thumb_Loaded(object sender, RoutedEventArgs e)
    {
        var image = (Image)sender;
        if (image.DataContext is not VaultNode node || node.IsDir || (!node.HasThumb && !node.IsImage)) return;
        _images.Add(image);
        var gen = Vm.Generation;
        var decodeDim = Vm.IsGridView ? 220 : 96;
        bool Current() => image.IsLoaded && IsVisible && ReferenceEquals(image.DataContext, node) && gen == Vm.Generation;
        await _thumbSlots.WaitAsync();
        byte[]? fallback = null;
        try
        {
            if (!Current()) return;
            var bytes = await Vm.GetThumbnailAsync(node);
            if (bytes == null && Current() && node.IsImage && node.Size is > 0 and <= VaultBrowserViewModel.MaxImagePreviewBytes)
            {
                using var input = new VaultRangeStream(App.Current.Client, node.Id, (long)node.Size);
                fallback = new byte[(int)node.Size];
                _pendingImages.Add(fallback);
                for (int offset = 0; offset < fallback.Length;)
                {
                    var count = await input.ReadAsync(fallback.AsMemory(offset));
                    if (!Current() || count == 0) return;
                    offset += count;
                }
                bytes = fallback;
            }
            if (!Current() || bytes == null) return;
            image.Source = PreviewWindow.DecodeInMemory(bytes, maxDecodeDimension: decodeDim);
        }
        catch (Exception ex) when (ex is DaemonException or IOException or FormatException or NotSupportedException or FileFormatException or ArgumentException or OverflowException or OutOfMemoryException or InvalidOperationException or OperationCanceledException or System.Runtime.InteropServices.COMException) { }
        finally
        {
            if (fallback != null)
            {
                _pendingImages.Remove(fallback);
                CryptographicOperations.ZeroMemory(fallback);
            }
            _thumbSlots.Release();
        }
    }

    private void Sort_Changed(object s, SelectionChangedEventArgs e) { if (SortBox.SelectedItem is SortKey k) Vm.Sort = k; }
    private async void Back_Click(object s, RoutedEventArgs e) => await Vm.GoBackAsync();
    private async void Forward_Click(object s, RoutedEventArgs e) => await Vm.GoForwardAsync();
    private async void Refresh_Click(object s, RoutedEventArgs e) => await Vm.RefreshAsync();
    private async void Crumb_Click(object s, RoutedEventArgs e) => await Vm.OpenFolderAsync((string)((Button)s).Tag);
    private async void Search_Click(object s, RoutedEventArgs e) => await Vm.SearchAsync();
    private void Cut_Click(object s, RoutedEventArgs e) => Vm.CutSelection();
    private async void Paste_Click(object s, RoutedEventArgs e) => await Vm.PasteAsync();

    private async void NewFolder_Click(object s, RoutedEventArgs e)
    {
        if (InputDialog.Ask(this, "New Folder", "Folder name", "New Folder") is { } name) await Vm.CreateFolderAsync(name);
    }

    private async void Rename_Click(object s, RoutedEventArgs e)
    {
        if (ActiveSelected.FirstOrDefault() is { } n && InputDialog.Ask(this, "Rename", "New name", n.Title) is { } name)
            await Vm.RenameAsync(n, name);
    }

    private async void Delete_Click(object s, RoutedEventArgs e)
    {
        SyncSelectionFromActivePane();
        if (Vm.SelectedIds.Count == 0) return;
        if (MessageBox.Show(this, $"Move {Vm.SelectedIds.Count} item(s) to Trash?", "Move to Trash", MessageBoxButton.OKCancel, MessageBoxImage.Question) == MessageBoxResult.OK)
            await Vm.TrashSelectionAsync();
    }

    private void Versions_Click(object s, RoutedEventArgs e)
    {
        var list = ActiveSelected.ToList();
        if (list.Count != 1)
        {
            Vm.ErrorMessage = "Select a single item to view its version history.";
            return;
        }
        var n = list[0];
        new VersionHistoryWindow(n.Id, n.Title, n.IsDir) { Owner = this }.Show();
    }

    private async void Export_Click(object s, RoutedEventArgs e)
    {
        SyncSelectionFromActivePane();
        if (Vm.SelectedIds.Count == 0) return;
        var d = new OpenFolderDialog { Title = "Export decrypted copies to" };
        if (d.ShowDialog(this) == true) await Vm.ExportSelectionAsync(d.FolderName);
    }

    private async void Pin_Click(object s, RoutedEventArgs e)
    {
        foreach (var n in ActiveSelected.ToList()) await Vm.SetPinnedAsync(n, true);
    }

    private async void Unpin_Click(object s, RoutedEventArgs e)
    {
        if (PinList.SelectedItem is PinInfo p) await Vm.SetPinnedAsync(p.Node, false);
    }

    private async void DownloadPins_Click(object s, RoutedEventArgs e) { await Vm.DownloadPinsAsync(); await Vm.RefreshPinsAsync(); }

    private async void Upload_Click(object s, RoutedEventArgs e)
    {
        var d = new OpenFileDialog { Multiselect = true, Title = "Upload to vault" };
        if (d.ShowDialog(this) == true) await UploadAsync(d.FileNames);
    }

    private Task<int> UploadAsync(IReadOnlyList<string> paths) => Vm.UploadAsync(paths, check =>
    {
        var n = check.Conflicts?.Count ?? 0;
        var r = MessageBox.Show(this, $"{n} item(s) already exist.\nYes = Replace · No = Keep both · Cancel = Skip conflicts",
            "Upload conflicts", MessageBoxButton.YesNoCancel, MessageBoxImage.Question);
        return Task.FromResult<ConflictPolicy?>(r switch
        {
            MessageBoxResult.Yes => ConflictPolicy.Overwrite,
            MessageBoxResult.No => ConflictPolicy.KeepBoth,
            MessageBoxResult.Cancel => ConflictPolicy.Skip,
            _ => null,
        });
    });

    private async void Enqueue_Click(object s, RoutedEventArgs e)
    {
        var d = new OpenFileDialog { Multiselect = true, Title = "Queue for upload" };
        if (d.ShowDialog(this) != true) return;
        foreach (var f in d.FileNames) await Vm.EnqueueAsync(f);
    }

    private async void LoadMoreFiles_Click(object s, RoutedEventArgs e) => await Vm.LoadMoreItemsAsync();
    private async void LoadMoreSearch_Click(object s, RoutedEventArgs e) => await Vm.LoadMoreSearchAsync();
    private async void LoadMorePins_Click(object s, RoutedEventArgs e) => await Vm.LoadMorePinsAsync();
    private async void LoadMoreTrash_Click(object s, RoutedEventArgs e) => await Vm.LoadMoreTrashAsync();
    private async void LoadMoreDeleted_Click(object s, RoutedEventArgs e) => await Vm.LoadMoreDeletedAsync();

    private async void RefreshTrash_Click(object s, RoutedEventArgs e) => await Vm.RefreshTrashAsync();
    private async void FilterDeleted_Click(object s, RoutedEventArgs e) => await Vm.SearchDeletedNodesAsync();

    private async void RestoreTrash_Click(object s, RoutedEventArgs e)
    {
        var ids = TrashList.SelectedItems.Cast<TrashItem>().Select(t => t.Node.Id).ToList();
        if (ids.Count == 0) return;
        await Vm.RestoreTrashAsync(ids);
    }

    private async void PurgeTrash_Click(object s, RoutedEventArgs e)
    {
        var ids = TrashList.SelectedItems.Cast<TrashItem>().Select(t => t.Node.Id).ToList();
        if (ids.Count == 0) return;
        if (MessageBox.Show(this, $"Permanently delete {ids.Count} item(s) from Trash?", "Delete Permanently", MessageBoxButton.OKCancel, MessageBoxImage.Warning) == MessageBoxResult.OK)
            await Vm.PurgeTrashAsync(ids);
    }

    private async void EmptyTrash_Click(object s, RoutedEventArgs e)
    {
        if (Vm.TrashItems.Count == 0 && Vm.TotalTrash == 0) return;
        if (MessageBox.Show(this, "Permanently delete all items currently in Trash?", "Empty Trash", MessageBoxButton.OKCancel, MessageBoxImage.Warning) == MessageBoxResult.OK)
            await Vm.EmptyTrashAsync();
    }

    private void TrashVersions_Click(object s, RoutedEventArgs e)
    {
        var items = TrashList.SelectedItems.Cast<TrashItem>().ToList();
        if (items.Count != 1) { Vm.ErrorMessage = "Select a single trashed item to view its version history."; return; }
        var item = items[0];
        new VersionHistoryWindow(item.Node.Id, item.Title, item.Node.IsDir) { Owner = this }.Show();
    }

    private void DeletedVersions_Click(object s, RoutedEventArgs e)
    {
        if (DeletedList.SelectedItem is not DeletedVaultNode d) { Vm.ErrorMessage = "Select a deleted item to inspect or restore its revisions."; return; }
        new VersionHistoryWindow(d.Id, d.Name, d.IsDir) { Owner = this }.Show();
    }

    private void DeletedVersions_DoubleClick(object s, MouseButtonEventArgs e) => DeletedVersions_Click(s, e);

    private ulong? JobId => (JobList.SelectedItem as DurableTransferJob)?.Id;
    private async void RunQueue_Click(object s, RoutedEventArgs e) => await Vm.RunQueueAsync();
    private async void CancelJob_Click(object s, RoutedEventArgs e) { if (JobId is { } id) await Vm.CancelTransferAsync(id); }
    private async void ResumeJob_Click(object s, RoutedEventArgs e) { if (JobId is { } id) await Vm.ResumeTransferAsync(id); }
    private async void RemoveJob_Click(object s, RoutedEventArgs e) { if (JobId is { } id) await Vm.RemoveTransferAsync(id); }
    private async void Policy_Click(object s, RoutedEventArgs e) => await Vm.ApplyScheduleAsync();

    private async void Server_Click(object s, RoutedEventArgs e) => await Vm.RefreshServerAsync();
    private async void ClearCache_Click(object s, RoutedEventArgs e) => await Vm.ClearCacheAsync();
    private async void Checkpoint_Click(object s, RoutedEventArgs e) => await Vm.PublishCheckpointAsync();
    private async void Gc_Click(object s, RoutedEventArgs e) => await Vm.GcPreviewAsync();
    private async void Sweep_Click(object s, RoutedEventArgs e) => await Vm.SweepPreviewAsync();

    private async void SweepOk_Click(object s, RoutedEventArgs e)
    {
        if (MessageBox.Show(this, "Permanently remove the previewed unreferenced data from the server?", "Managed sweep",
                MessageBoxButton.OKCancel, MessageBoxImage.Warning) == MessageBoxResult.OK)
            await Vm.SweepConfirmAsync();
    }

    private async void SweepCancel_Click(object s, RoutedEventArgs e) => await Vm.SweepCancelAsync();
}
