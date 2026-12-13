param([int]$AppProcessId)
# Audit L-2: a failed Get-Process/GetMenu must abort loudly, never fall
# through to the coordinate/command paths with a null or uninitialized handle.
$ErrorActionPreference = 'Stop'
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class DesktopMenu {
  [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern IntPtr GetMenu(IntPtr window);
  [DllImport("user32.dll")] public static extern IntPtr GetSubMenu(IntPtr menu, int position);
  [DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr menu);
  [DllImport("user32.dll")] public static extern uint GetMenuItemID(IntPtr menu, int position);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindow(string className, string title);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetMenuString(IntPtr menu, uint item, System.Text.StringBuilder text, int count, uint flags);
  [DllImport("user32.dll")] public static extern bool GetMenuItemRect(IntPtr window, IntPtr menu, uint position, out Rect rect);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr context);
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
# Audit L-2: initialize `$popup` — the `GetMenu`-success path never assigns
# it, and the zero-check below compares against `[IntPtr]::Zero`, not `$null`.
$popup = [IntPtr]::Zero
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
# Audit F7: both native paths failed (no popup menu, no command) — the old
# blind fallback clicked fixed scaled screen coordinates to hit the in-page
# adblock row. In CI that stray click lands on page content; fail loudly
# instead, exactly like the zero-hwnd guard above (R11) and the (0,0) guard
# that used to protect this block.
Write-ToggleDebug "no native path available menu=$menu"
throw 'No native adblock toggle path available; refusing blind coordinate click'
