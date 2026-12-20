using System.IO;
using System.Security.Cryptography;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Windows.Threading;
using SsyncWinApp.Media;
using SsyncWinCore;
using Windows.Data.Pdf;
using Windows.Storage.Streams;

namespace SsyncWinApp;

/// Vault preview. Plaintext stays in RAM only: images decode from a MemoryStream (OnLoad), text is a string,
/// PDF pages render into in-memory streams, audio/video feed Media Foundation through MfByteStream. No temp files, no WebView.
public sealed class PreviewWindow : Window
{
    private readonly PreviewContent _content;
    private readonly long _generation;
    private MfInMemoryMediaPlayer? _player;
    private MfVideoHost? _host;
    private DispatcherTimer? _timer;
    private PdfDocument? _pdf;
    private IRandomAccessStream? _pdfStream;
    private uint _page;
    private readonly Image _pdfImage = new() { Stretch = Stretch.Uniform };
    private readonly TextBlock _status = new() { Margin = new Thickness(8), TextWrapping = TextWrapping.Wrap };

    public PreviewWindow(PreviewContent content)
    {
        _content = content;
        _generation = App.Current.Browser.Generation;
        Title = content.Node?.Title ?? "Preview";
        Width = 960;
        Height = 680;
        WindowStartupLocation = WindowStartupLocation.CenterOwner;
        SetResourceReference(BackgroundProperty, "SurfaceWindowBrush");
        App.Shield(this);
        App.Current.WipeRequested += Wipe;
        App.Current.Browser.PropertyChanged += OnBrowser;

        var res = Application.Current.Resources;
        var headerBar = new Border
        {
            Padding = new Thickness(16, 10, 16, 10),
            BorderThickness = new Thickness(0, 0, 0, 1),
        };
        headerBar.SetResourceReference(Border.BackgroundProperty, "SurfaceSidebarBrush");
        headerBar.SetResourceReference(Border.BorderBrushProperty, "BorderSubtleBrush");

        var titleText = new TextBlock
        {
            Text = content.Node?.Title ?? "Preview",
            FontSize = 14.5,
            FontWeight = FontWeights.Bold,
            VerticalAlignment = VerticalAlignment.Center,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        titleText.SetResourceReference(TextBlock.ForegroundProperty, "TextPrimaryBrush");

        var metaText = new TextBlock
        {
            Text = content.Node is { } n ? $"{n.KindLabel} · {n.FormattedSize}" : "In-memory encrypted preview",
            FontSize = 12,
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(12, 0, 0, 0),
        };
        metaText.SetResourceReference(TextBlock.ForegroundProperty, "TextSecondaryBrush");

        var closeBtn = new Button
        {
            Content = "Close",
            Style = (Style)res["SecondaryPillButtonStyle"],
            IsCancel = true,
            Padding = new Thickness(12, 4, 12, 4),
        };
        closeBtn.Click += (_, _) => Close();

        var headerDock = new DockPanel();
        DockPanel.SetDock(closeBtn, Dock.Right);
        headerDock.Children.Add(closeBtn);
        headerDock.Children.Add(titleText);
        headerDock.Children.Add(metaText);
        headerBar.Child = headerDock;

        _status.SetResourceReference(TextBlock.ForegroundProperty, "TextSecondaryBrush");
        _status.FontSize = 12;

        var card = new Border
        {
            Style = (Style)res["CardBorderStyle"],
            Padding = new Thickness(10),
            Margin = new Thickness(14, 12, 14, 6),
            Child = Build(),
        };

        var root = new DockPanel();
        DockPanel.SetDock(headerBar, Dock.Top);
        DockPanel.SetDock(_status, Dock.Bottom);
        root.Children.Add(headerBar);
        root.Children.Add(_status);
        root.Children.Add(card);
        Content = root;
    }

    private UIElement Build() => _content.Kind switch
    {
        PreviewKind.Image => BuildImage(),
        PreviewKind.Text => BuildText(),
        PreviewKind.Pdf => BuildPdf(),
        PreviewKind.Audio or PreviewKind.Video => BuildMedia(),
        _ => BuildUnsupported(),
    };

    private UIElement BuildText()
    {
        var box = new TextBox
        {
            Text = _content.Text ?? "",
            IsReadOnly = true,
            BorderThickness = new Thickness(0),
            Background = Brushes.Transparent,
            FontFamily = new FontFamily("Cascadia Mono, Consolas"),
            FontSize = 13,
            Padding = new Thickness(8),
            VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
            HorizontalScrollBarVisibility = ScrollBarVisibility.Auto,
            IsUndoEnabled = false,
        };
        box.SetResourceReference(TextBox.ForegroundProperty, "TextPrimaryBrush");
        if (_content.Truncated) _status.Text = "Showing first 512 KB of text preview (in-memory only).";
        return box;
    }

    private UIElement BuildUnsupported()
    {
        var tb = new TextBlock
        {
            Text = "No inline preview is available for this file format. Export a copy to open it in an external app.",
            FontSize = 13,
            TextWrapping = TextWrapping.Wrap,
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(24),
        };
        tb.SetResourceReference(TextBlock.ForegroundProperty, "TextSecondaryBrush");
        return tb;
    }

    public const int MaxImageDimension = 16_384;
    public const long MaxImagePixels = 64_000_000L;
    public const int MaxPreviewDecodeDimension = 4_096;

    /// Decodes fully during EndInit (OnLoad) so the source buffer can be zeroed straight after,
    /// enforcing a header dimension / pixel budget before allocating decoded pixel memory.
    public static BitmapImage DecodeInMemory(byte[] bytes, int maxDecodeDimension = MaxPreviewDecodeDimension)
    {
        int width, height;
        using (var probe = new MemoryStream(bytes, false))
        {
            var decoder = BitmapDecoder.Create(probe, BitmapCreateOptions.DelayCreation | BitmapCreateOptions.IgnoreColorProfile, BitmapCacheOption.None);
            if (decoder.Frames.Count == 0) throw new FileFormatException("Image has no frames.");
            width = decoder.Frames[0].PixelWidth;
            height = decoder.Frames[0].PixelHeight;
        }
        if (width <= 0 || height <= 0 || width > MaxImageDimension || height > MaxImageDimension || (long)width * height > MaxImagePixels)
            throw new NotSupportedException("Image dimensions exceed preview budget.");

        using var ms = new MemoryStream(bytes, false);
        var bmp = new BitmapImage();
        bmp.BeginInit();
        bmp.CacheOption = BitmapCacheOption.OnLoad;
        bmp.CreateOptions = BitmapCreateOptions.IgnoreColorProfile;
        if (maxDecodeDimension > 0 && (width > maxDecodeDimension || height > maxDecodeDimension))
        {
            if (height > width) bmp.DecodePixelHeight = maxDecodeDimension;
            else bmp.DecodePixelWidth = maxDecodeDimension;
        }
        bmp.StreamSource = ms;
        bmp.EndInit();
        bmp.Freeze();
        return bmp;
    }

    private UIElement BuildImage()
    {
        if (_content.Bytes is not { } b) return new TextBlock { Text = "Image is too large to preview." };
        try
        {
            var img = new Image { Source = DecodeInMemory(b), Stretch = Stretch.Uniform };
            CryptographicOperations.ZeroMemory(b);
            if (_content.Truncated) _status.Text = "Preview truncated.";
            return img;
        }
        catch (Exception e) when (e is NotSupportedException or FileFormatException or IOException or ArgumentException or OverflowException or OutOfMemoryException or System.Runtime.InteropServices.COMException)
        {
            CryptographicOperations.ZeroMemory(b);
            return new TextBlock { Text = "This image format or resolution can't be previewed.", Margin = new Thickness(24) };
        }
    }

    private UIElement BuildPdf()
    {
        var bar = new StackPanel { Orientation = Orientation.Horizontal, Margin = new Thickness(8) };
        var prev = new Button { Content = "Previous page", Margin = new Thickness(0, 0, 8, 0) };
        var next = new Button { Content = "Next page" };
        prev.Click += async (_, _) => { if (_page > 0) { _page--; await RenderPageAsync(); } };
        next.Click += async (_, _) => { if (_pdf != null && _page + 1 < _pdf.PageCount) { _page++; await RenderPageAsync(); } };
        bar.Children.Add(prev);
        bar.Children.Add(next);
        var dock = new DockPanel();
        DockPanel.SetDock(bar, Dock.Top);
        dock.Children.Add(bar);
        dock.Children.Add(new ScrollViewer { Content = _pdfImage, HorizontalScrollBarVisibility = ScrollBarVisibility.Auto });
        Loaded += async (_, _) => await OpenPdfAsync();
        return dock;
    }

    private async Task OpenPdfAsync()
    {
        if (_content.Stream is not { } s) return;
        try
        {
            _pdfStream = s.AsRandomAccessStream();
            _pdf = await PdfDocument.LoadFromStreamAsync(_pdfStream);
            if (IsStale) { Wipe(); return; }
            await RenderPageAsync();
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or System.Runtime.InteropServices.COMException or ObjectDisposedException)
        {
            _status.Text = "This PDF can't be opened.";
        }
    }

    private async Task RenderPageAsync()
    {
        if (_pdf == null) return;
        using var page = _pdf.GetPage(_page);
        using var ras = new InMemoryRandomAccessStream();
        var scale = Math.Max(1.0, VisualTreeHelper.GetDpi(this).DpiScaleX * 1.5);
        await page.RenderToStreamAsync(ras, new PdfPageRenderOptions { DestinationWidth = (uint)(page.Size.Width * scale) });
        if (IsStale) return;
        var bytes = new byte[ras.Size];
        using (var read = ras.AsStreamForRead()) await read.ReadExactlyAsync(bytes);
        try { _pdfImage.Source = DecodeInMemory(bytes); }
        finally { CryptographicOperations.ZeroMemory(bytes); }
        _status.Text = $"Page {_page + 1} of {_pdf.PageCount}";
    }

    private UIElement BuildMedia()
    {
        _host = new MfVideoHost();
        var grid = new DockPanel();
        var bar = new StackPanel { Orientation = Orientation.Horizontal, Margin = new Thickness(8) };
        var play = new Button { Content = "Play / Pause", Margin = new Thickness(0, 0, 8, 0) };
        var stop = new Button { Content = "Stop", Margin = new Thickness(0, 0, 8, 0) };
        var seek = new Slider { Width = 420, Minimum = 0, Maximum = 1, VerticalAlignment = VerticalAlignment.Center };
        var vol = new Slider { Width = 100, Minimum = 0, Maximum = 1, Value = 1, Margin = new Thickness(8, 0, 0, 0), VerticalAlignment = VerticalAlignment.Center };
        System.Windows.Automation.AutomationProperties.SetName(seek, "Position");
        System.Windows.Automation.AutomationProperties.SetName(vol, "Volume");
        foreach (var c in new UIElement[] { play, stop, seek, vol }) bar.Children.Add(c);
        DockPanel.SetDock(bar, Dock.Bottom);
        grid.Children.Add(bar);
        grid.Children.Add(_host);

        var dragging = false;
        play.Click += (_, _) => Try(() => { if (_player!.State == MfPlaybackState.Playing) _player.Pause(); else _player.Play(); });
        stop.Click += (_, _) => Try(() => _player!.Stop());
        seek.AddHandler(Thumb.DragStartedEvent, new DragStartedEventHandler((_, _) => dragging = true));
        seek.AddHandler(Thumb.DragCompletedEvent, new DragCompletedEventHandler((_, _) =>
        {
            dragging = false;
            Try(() => { if (_player!.Duration is { } d) _player.Seek(TimeSpan.FromTicks((long)(d.Ticks * seek.Value))); });
        }));
        vol.ValueChanged += (_, _) => Try(() => _player!.Volume = (float)vol.Value);

        _host.Loaded += (_, _) =>
        {
            if (_player != null || _content.Stream is not { } s) return;
            try
            {
                _player = new MfInMemoryMediaPlayer(_host.VideoHwnd);
                _host.VideoInvalidated += (_, _) => Try(() => _player.UpdateVideo());
                _player.StateChanged += (_, st, hr) => _status.Text = st == MfPlaybackState.Failed ? $"Playback failed (0x{hr:X8})." : st.ToString();
                _player.Open(s, MimeOf(_content.Node!));
            }
            catch (Exception e) when (e is System.Runtime.InteropServices.COMException or InvalidOperationException or ArgumentException)
            {
                _status.Text = "This media can't be played.";
            }
            _timer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(500) };
            _timer.Tick += (_, _) =>
            {
                if (dragging || _player == null) return;
                try
                {
                    if (_player.Duration is { Ticks: > 0 } d && _player.Position is { } p) seek.Value = (double)p.Ticks / d.Ticks;
                }
                catch (Exception e) when (e is System.Runtime.InteropServices.COMException or InvalidOperationException or ObjectDisposedException) { }
            };
            _timer.Start();
        };
        return grid;
    }

    private void Try(Action a)
    {
        if (_player == null) return;
        try { a(); }
        catch (Exception e) when (e is System.Runtime.InteropServices.COMException or InvalidOperationException or ObjectDisposedException) { }
    }

    /// Vault metadata MIME first; extension map only as a fallback (no sniffing via file names on disk).
    public static string MimeOf(VaultNode n) => n.Mime is { Length: > 0 } m && m.Contains('/') ? m : n.Extension switch
    {
        "mp4" or "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "wmv" => "video/x-ms-wmv",
        "mp3" => "audio/mpeg",
        "m4a" or "aac" => "audio/mp4",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "wma" => "audio/x-ms-wma",
        _ => "application/octet-stream",
    };

    private bool IsStale =>
        App.Current.Browser.Generation != _generation ||
        (!ReferenceEquals(App.Current.Browser.Preview, _content) && !ReferenceEquals(App.Current.Browser.VersionPreview, _content));

    private void OnBrowser(object? s, System.ComponentModel.PropertyChangedEventArgs e)
    {
        if (e.PropertyName is nameof(VaultBrowserViewModel.Preview) or nameof(VaultBrowserViewModel.VersionPreview) && IsStale)
            Dispatcher.Invoke(Wipe);
    }

    private bool _closed;

    /// Lock/close wipe: stop MF first (cancels in-flight reads), then drop pages/images, then the shared preview.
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
        App.Current.Browser.PropertyChanged -= OnBrowser;
        _timer?.Stop();
        _player?.Dispose();
        _player = null;
        _pdfImage.Source = null;
        _pdf = null;
        _pdfStream?.Dispose();
        _pdfStream = null;
        if (Content is DockPanel d) d.Children.Clear();
        _host?.Dispose();
        if (ReferenceEquals(App.Current.Browser.Preview, _content)) App.Current.Browser.ClosePreview();
        else if (ReferenceEquals(App.Current.Browser.VersionPreview, _content)) App.Current.Browser.CloseVersionPreview();
        else _content.Dispose();
    }

    protected override void OnClosed(EventArgs e)
    {
        Release();
        base.OnClosed(e);
    }
}
