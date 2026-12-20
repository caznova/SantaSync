using System.Windows;
using System.Windows.Controls;

namespace SsyncWinApp;

/// Modern card-styled single-line prompt (new folder, rename).
public static class InputDialog
{
    public static string? Ask(Window owner, string title, string label, string initial)
    {
        var res = Application.Current.Resources;
        var titleBlock = new TextBlock { Text = title, FontSize = 16, FontWeight = FontWeights.Bold, Margin = new Thickness(0, 0, 0, 4) };
        titleBlock.SetResourceReference(TextBlock.ForegroundProperty, "TextPrimaryBrush");

        var labelBlock = new TextBlock { Text = label, FontSize = 12.5, Margin = new Thickness(0, 0, 0, 6) };
        labelBlock.SetResourceReference(TextBlock.ForegroundProperty, "TextSecondaryBrush");

        var box = new TextBox { Text = initial, Padding = new Thickness(10, 7, 10, 7), FontSize = 13.5, Margin = new Thickness(0, 0, 0, 16) };
        System.Windows.Automation.AutomationProperties.SetName(box, label);

        var ok = new Button { Content = "Confirm", Style = (Style)res["PrimaryPillButtonStyle"], IsDefault = true, MinWidth = 96, Margin = new Thickness(0, 0, 8, 0) };
        var cancel = new Button { Content = "Cancel", Style = (Style)res["SecondaryPillButtonStyle"], IsCancel = true, MinWidth = 88 };
        var buttons = new StackPanel { Orientation = Orientation.Horizontal, HorizontalAlignment = HorizontalAlignment.Right, Children = { ok, cancel } };

        var card = new Border
        {
            Style = (Style)res["CardBorderStyle"],
            Margin = new Thickness(14),
            Child = new StackPanel { Children = { titleBlock, labelBlock, box, buttons } },
        };

        var w = new Window
        {
            Title = title,
            Owner = owner,
            Width = 420,
            SizeToContent = SizeToContent.Height,
            ResizeMode = ResizeMode.NoResize,
            WindowStartupLocation = WindowStartupLocation.CenterOwner,
            ShowInTaskbar = false,
            Content = card,
        };
        w.SetResourceReference(Window.BackgroundProperty, "SurfaceWindowBrush");
        ok.Click += (_, _) => w.DialogResult = true;
        w.Loaded += (_, _) => { box.Focus(); box.SelectAll(); };
        App.Shield(w);
        return w.ShowDialog() == true ? box.Text : null;
    }
}
