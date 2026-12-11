param([int]$AppProcessId)
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class DesktopMenu {
  [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct Point { public int X, Y; }
  [DllImport("user32.dll")] public static extern IntPtr GetMenu(IntPtr window);
  [DllImport("user32.dll")] public static extern IntPtr GetSubMenu(IntPtr menu, int position);
  [DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr menu);
  [DllImport("user32.dll")] public static extern uint GetMenuItemID(IntPtr menu, int position);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindow(string className, string title);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetMenuString(IntPtr menu, uint item, System.Text.StringBuilder text, int count, uint flags);
  [DllImport("user32.dll")] public static extern bool GetMenuItemRect(IntPtr window, IntPtr menu, uint position, out Rect rect);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr window, ref Point point);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr context);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr window);
}
'@
[DesktopMenu]::SetProcessDpiAwarenessContext([IntPtr]::new(-4)) | Out-Null
$window = (Get-Process -Id $AppProcessId).MainWindowHandle
# Never fall through to a fixed-coordinate click with no window (R11).
if ($window -eq [IntPtr]::Zero) { throw 'App window handle is zero; refusing coordinate fallback' }
# Verification runs record which path the toggle took; CI logs surface it on failure.
function Write-ToggleDebug([string]$message) {
  $dir = $env:EVERGLOW_VERIFY_DATA_DIR
  if ($dir) { Add-Content -Path (Join-Path $dir 'toggle-adblock.txt') -Value $message -Encoding utf8 }
}
# Locate the adblock item by label instead of a fixed position, so menu
# insertions (e.g. zoom items) cannot silently retarget the click/command.
function Find-AdblockIndex([IntPtr]$m) {
  $count = [DesktopMenu]::GetMenuItemCount($m)
  for ($i = 0; $i -lt $count; $i++) {
    $label = New-Object System.Text.StringBuilder 256
    [DesktopMenu]::GetMenuString($m, $i, $label, 256, 0x400) | Out-Null
    if ($label.ToString().StartsWith('Block ads and trackers')) { return $i }
  }
  return -1
}
$menu = [DesktopMenu]::GetSubMenu([DesktopMenu]::GetMenu($window), 0)
if ($menu -eq [IntPtr]::Zero) {
  $popup = [DesktopMenu]::FindWindow('#32768', $null)
  if ($popup -ne [IntPtr]::Zero) {
    $menu = [DesktopMenu]::SendMessage($popup, 0x1E1, [IntPtr]::Zero, [IntPtr]::Zero)
  }
}
if ($popup -and $popup -ne [IntPtr]::Zero -and $menu -ne [IntPtr]::Zero) {
  $index = Find-AdblockIndex $menu
  if ($index -lt 0) { throw 'Native adblock menu item is missing' }
  $id = [DesktopMenu]::GetMenuItemID($menu, $index)
  if ($id -eq 4294967295) { throw 'Native adblock menu item is missing' }
  $bounds = New-Object DesktopMenu+Rect
  if (-not [DesktopMenu]::GetMenuItemRect([IntPtr]::Zero, $menu, $index, [ref]$bounds)) { throw 'Cannot inspect adblock menu bounds' }
  Write-ToggleDebug "popup index=$index id=$id rect=$($bounds.Left),$($bounds.Top)-$($bounds.Right),$($bounds.Bottom)"
  [DesktopMenu]::SetCursorPos([int](($bounds.Left + $bounds.Right) / 2), [int](($bounds.Top + $bounds.Bottom) / 2)) | Out-Null
  [DesktopMenu]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
  [DesktopMenu]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
  return
}
if ($menu -ne [IntPtr]::Zero) {
  $index = Find-AdblockIndex $menu
  $id = if ($index -ge 0) { [DesktopMenu]::GetMenuItemID($menu, $index) } else { 4294967295 }
  Write-ToggleDebug "command index=$index id=$id count=$([DesktopMenu]::GetMenuItemCount($menu))"
  if ($id -ne 4294967295) {
    [DesktopMenu]::SendMessage($window, 0x111, [IntPtr]::new($id), [IntPtr]::Zero) | Out-Null
    return
  }
}
$origin = New-Object DesktopMenu+Point
[DesktopMenu]::ClientToScreen($window, [ref]$origin) | Out-Null
# A (0,0) origin means ClientToScreen failed; clicking fixed desktop
# coordinates would hit whatever is under the cursor (R11).
if ($origin.X -eq 0 -and $origin.Y -eq 0) { throw 'Fallback click origin is (0,0); refusing coordinate click' }
Write-ToggleDebug "fallback click menu=$menu"
# Scale fixed layout offsets by the window's DPI so the fallback row lands on
# the in-page adblock item at resolutions above 100%.
$dpi = [DesktopMenu]::GetDpiForWindow($window)
if ($dpi -eq 0) { $dpi = 96 }
$scale = [double]$dpi / 96.0
$clickX = $origin.X + [int](88 * $scale)
# In-page dropdown adblock row: below Home/Reload/Fullscreen, Zoom In/Out/Actual
# Size, and the separator (165 was the pre-zoom position).
$clickY = $origin.Y + [int](261 * $scale)
[DesktopMenu]::SetCursorPos($clickX, $clickY) | Out-Null
[DesktopMenu]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
[DesktopMenu]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
