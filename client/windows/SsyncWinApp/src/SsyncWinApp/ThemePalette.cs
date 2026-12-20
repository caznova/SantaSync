using System.Windows;
using System.Windows.Media;
using Microsoft.Win32;

namespace SsyncWinApp;

/// Adaptive Modern Glass & Clean Cards palette for Light and Dark modes.
/// Updates Application.Current.Resources dynamically when ThemeMode or Windows system theme changes.
public static class ThemePalette
{
    private static string _configuredMode = "System";
    private static bool _hooked;

    public static void Apply(string? themePreference)
    {
        _configuredMode = themePreference is "Light" or "Dark" ? themePreference : "System";
        Application.Current.ThemeMode = _configuredMode switch
        {
            "Light" => ThemeMode.Light,
            "Dark" => ThemeMode.Dark,
            _ => ThemeMode.System,
        };

        if (!_hooked)
        {
            _hooked = true;
            SystemEvents.UserPreferenceChanged += (_, _) =>
            {
                if (_configuredMode == "System")
                    Application.Current?.Dispatcher.InvokeAsync(RefreshBrushes);
            };
        }

        RefreshBrushes();
    }

    public static bool IsDarkActive()
    {
        if (_configuredMode == "Dark") return true;
        if (_configuredMode == "Light") return false;
        try
        {
            using var key = Registry.CurrentUser.OpenSubKey(@"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
            if (key?.GetValue("AppsUseLightTheme") is int light) return light == 0;
        }
        catch { }
        return false;
    }

    private static void RefreshBrushes()
    {
        if (Application.Current?.Resources is not { } res) return;
        var dark = IsDarkActive();

        if (dark)
        {
            SetBrush(res, "SurfaceWindowBrush", "#12151E");
            SetBrush(res, "SurfaceSidebarBrush", "#181C27");
            SetBrush(res, "SurfaceCardBrush", "#1E2433");
            SetBrush(res, "SurfaceCardSubtleBrush", "#252C3E");
            SetBrush(res, "SurfaceHoverBrush", "#2C354B");
            SetBrush(res, "BorderSubtleBrush", "#313A50");
            SetBrush(res, "BorderStrongBrush", "#414D69");
            SetBrush(res, "TextPrimaryBrush", "#F3F5FA");
            SetBrush(res, "TextSecondaryBrush", "#9CA6BA");
            SetBrush(res, "TextMutedBrush", "#6E7891");
            SetBrush(res, "AccentBrandBrush", "#4F8BFF");
            SetBrush(res, "AccentHoverBrush", "#6BA0FF");
            SetBrush(res, "AccentOnBrandBrush", "#FFFFFF");
            SetBrush(res, "AccentSoftBrush", "#284F8BFF");
            SetBrush(res, "AccentBorderBrush", "#554F8BFF");
            SetBrush(res, "SuccessBrush", "#34D399");
            SetBrush(res, "SuccessSoftBrush", "#2410B981");
            SetBrush(res, "WarningBrush", "#FBBF24");
            SetBrush(res, "WarningSoftBrush", "#24F59E0B");
            SetBrush(res, "DangerBrush", "#F87171");
            SetBrush(res, "DangerSoftBrush", "#24EF4444");
            SetBrush(res, "DangerBorderBrush", "#55EF4444");
        }
        else
        {
            SetBrush(res, "SurfaceWindowBrush", "#F3F6FB");
            SetBrush(res, "SurfaceSidebarBrush", "#E9EFF8");
            SetBrush(res, "SurfaceCardBrush", "#FFFFFF");
            SetBrush(res, "SurfaceCardSubtleBrush", "#F6F8FC");
            SetBrush(res, "SurfaceHoverBrush", "#E2E9F5");
            SetBrush(res, "BorderSubtleBrush", "#DCE3F0");
            SetBrush(res, "BorderStrongBrush", "#C5D0E4");
            SetBrush(res, "TextPrimaryBrush", "#0F172A");
            SetBrush(res, "TextSecondaryBrush", "#556277");
            SetBrush(res, "TextMutedBrush", "#7E8B9F");
            SetBrush(res, "AccentBrandBrush", "#2563EB");
            SetBrush(res, "AccentHoverBrush", "#1D4ED8");
            SetBrush(res, "AccentOnBrandBrush", "#FFFFFF");
            SetBrush(res, "AccentSoftBrush", "#182563EB");
            SetBrush(res, "AccentBorderBrush", "#442563EB");
            SetBrush(res, "SuccessBrush", "#059669");
            SetBrush(res, "SuccessSoftBrush", "#1A10B981");
            SetBrush(res, "WarningBrush", "#D97706");
            SetBrush(res, "WarningSoftBrush", "#1CF59E0B");
            SetBrush(res, "DangerBrush", "#DC2626");
            SetBrush(res, "DangerSoftBrush", "#16EF4444");
            SetBrush(res, "DangerBorderBrush", "#44EF4444");
        }
    }

    private static void SetBrush(ResourceDictionary dict, string key, string hex)
    {
        var color = (Color)ColorConverter.ConvertFromString(hex);
        var brush = new SolidColorBrush(color);
        brush.Freeze();
        dict[key] = brush;
    }
}
