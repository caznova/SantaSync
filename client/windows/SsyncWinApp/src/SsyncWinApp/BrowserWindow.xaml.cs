using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using Microsoft.Win32;
using System.IO;
using System.Security.Cryptography;
using System.Windows.Data;
using System.Windows.Media.Imaging;
using SsyncWinCore;

namespace SsyncWinApp;

public partial class BrowserWindow : Window
{
    private VaultBrowserViewModel Vm => App.Current.Browser;

    public BrowserWindow()
    {
        InitializeComponent();
        DataContext = Vm;
        App.Shield(this);
        SortBox.ItemsSource = Enum.GetValues<SortKey>();
        SortBox.SelectedItem = Vm.Sort;
        Vm.PropertyChanged += OnVm;
        App.Current.WipeRequested += ClearImages;
        Drop += async (_, e) => { if (e.Data.GetData(DataFormats.FileDrop) is string[] p) await UploadAsync(p); };
        Loaded += async (_, _) => await Vm.RefreshAsync();
    }

    private void OnVm(object? s, System.ComponentModel.PropertyChangedEventArgs e) => Dispatcher.Invoke(() =>
    {
        if (e.PropertyName is nameof(VaultBrowserViewModel.ServerInfo) or nameof(VaultBrowserViewModel.GcInfo))
            InfoBox.Text = $"{Vm.ServerInfo}\n{Vm.GcInfo}";
    });

    protected override void OnClosed(EventArgs e)
    {
        App.Current.WipeRequested -= ClearImages;
        ClearImages();
        Vm.PropertyChanged -= OnVm;
        Vm.ClosePreview();
        Vm.ClearThumbnails();
        base.OnClosed(e);
    }

    private IEnumerable<VaultNode> Selected => FileList.SelectedItems.Cast<VaultNode>();

    private void List_SelectionChanged(object s, SelectionChangedEventArgs e)
    {
        Vm.ClearSelection();
        foreach (var n in Selected) Vm.ToggleSelection(n.Id);
    }

    private async void Open_Click(object s, MouseButtonEventArgs e)
    {
        if (((ListView)s).SelectedItem is not VaultNode n) return;
        if (n.IsDir) { Tabs.SelectedIndex = 0; await Vm.OpenFolderAsync(n.Id); return; }
        if (await Vm.OpenPreviewAsync(n) && Vm.Preview is { } p) new PreviewWindow(p) { Owner = this }.Show();
    }

    private async void List_KeyDown(object s, KeyEventArgs e)
    {
        if (e.Key == Key.Enter) Open_Click(FileList, null!);
        else if (e.Key == Key.Back) await Vm.GoBackAsync();
        else if (e.Key == Key.Delete) Delete_Click(s, e);
        else if (e.Key == Key.F2) Rename_Click(s, e);
        else if (e.Key == Key.X && Keyboard.Modifiers == ModifierKeys.Control) Vm.CutSelection();
        else if (e.Key == Key.V && Keyboard.Modifiers == ModifierKeys.Control) await Vm.PasteAsync();
    }

    private async void Tabs_Changed(object s, SelectionChangedEventArgs e)
    {
        if (e.Source != Tabs) return;
        if (Tabs.SelectedIndex == 2) await Vm.RefreshPinsAsync();
        else if (Tabs.SelectedIndex == 3) await Vm.RefreshTransfersAsync();
        else if (Tabs.SelectedIndex == 4) await Vm.RefreshGcPendingAsync();
    }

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
            using var stream = new MemoryStream(bytes, writable: false);
            var bitmap = new BitmapImage();
            bitmap.BeginInit();
            bitmap.CacheOption = BitmapCacheOption.OnLoad;
            if (node.Height > node.Width) bitmap.DecodePixelHeight = 96;
            else bitmap.DecodePixelWidth = 96;
            bitmap.StreamSource = stream;
            bitmap.EndInit();
            bitmap.Freeze();
            image.Source = bitmap;
        }
        catch (Exception ex) when (ex is DaemonException or IOException or FormatException or NotSupportedException or ArgumentException or InvalidOperationException or OperationCanceledException or System.Runtime.InteropServices.COMException) { }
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
        if (FileList.SelectedItem is VaultNode n && InputDialog.Ask(this, "Rename", "New name", n.Title) is { } name) await Vm.RenameAsync(n, name);
    }

    private async void Delete_Click(object s, RoutedEventArgs e)
    {
        if (Vm.SelectedIds.Count == 0) return;
        if (MessageBox.Show(this, $"Delete {Vm.SelectedIds.Count} item(s) from the vault?", "Delete", MessageBoxButton.OKCancel, MessageBoxImage.Warning) == MessageBoxResult.OK)
            await Vm.DeleteSelectionAsync();
    }

    private async void Export_Click(object s, RoutedEventArgs e)
    {
        if (Vm.SelectedIds.Count == 0) return;
        var d = new OpenFolderDialog { Title = "Export decrypted copies to" };
        if (d.ShowDialog(this) == true) await Vm.ExportSelectionAsync(d.FolderName);
    }

    private async void Pin_Click(object s, RoutedEventArgs e)
    {
        foreach (var n in Selected.ToList()) await Vm.SetPinnedAsync(n, true);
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
