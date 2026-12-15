# SPDX-License-Identifier: Apache-2.0
# Probe the existing M326 foreground HWND; optionally inject one Ctrl chord.
param([Parameter(Mandatory)][int]$AppPid, [ValidateSet('N','L','Enter')][string]$Key)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class MenuProbe {
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern IntPtr GetMenu(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetSystemMenu(IntPtr h, bool revert);
  [DllImport("user32.dll")] public static extern uint GetMenuState(IntPtr menu, uint id, uint flags);
  [DllImport("user32.dll")] public static extern uint GetWindowLongW(IntPtr h, int index);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll")] static extern short GetAsyncKeyState(int vk);
  // INPUT's union must accommodate MOUSEINPUT on both 32- and 64-bit Windows.
  [StructLayout(LayoutKind.Sequential)] struct Keyboard {
    public ushort vk, scan; public uint flags, time; public UIntPtr extra;
  }
  [StructLayout(LayoutKind.Sequential)] struct Mouse {
    public int x, y; public uint data, flags, time; public UIntPtr extra;
  }
  [StructLayout(LayoutKind.Explicit)] struct Payload {
    [FieldOffset(0)] public Keyboard keyboard;
    [FieldOffset(0)] public Mouse mouse;
  }
  [StructLayout(LayoutKind.Sequential)] struct Input {
    public uint type; public Payload payload;
    public Input(ushort key, uint flags) : this() {
      type = 1; payload.keyboard.vk = key; payload.keyboard.flags = flags;
    }
  }
  [DllImport("user32.dll")] static extern uint SendInput(uint n, Input[] keys, int size);
  public static void Press(IntPtr hwnd, ushort vk) {
    foreach (int mod in new int[]{16, 17, 18, 91, 92, vk})
      if (GetAsyncKeyState(mod) < 0) throw new InvalidOperationException("Key already held");
    var keys = new Input[] { new Input(17,0), new Input(vk,0), new Input(vk,2), new Input(17,2) };
    if (hwnd != GetForegroundWindow()) throw new InvalidOperationException("Lost foreground");
    int size = Marshal.SizeOf(typeof(Input));
    if (size != (IntPtr.Size == 8 ? 40 : 28)) throw new InvalidOperationException("Invalid INPUT layout");
    uint sent = SendInput(4, keys, size);
    if (sent != 4) {
      if (sent > 0) SendInput(2, new Input[]{keys[2],keys[3]}, size);
      throw new InvalidOperationException("Incomplete SendInput");
    }
  }
}
'@
$p = Get-Process -Id $AppPid
$hwnd = $p.MainWindowHandle
if ($hwnd -eq [IntPtr]::Zero -or [MenuProbe]::GetForegroundWindow() -ne $hwnd) { throw 'Expected foreground app main window' }
if ($p.Path -ne $env:CODEFACTORY_M326_REAL_APP) { throw 'Not the expected M326 executable' }
if ($Key) {
  $vk = @{N=78; L=76; Enter=13}
  [MenuProbe]::Press($hwnd, $vk[$Key])
  return
}
$style = [MenuProbe]::GetWindowLongW($hwnd, -16)
$sys = [MenuProbe]::GetSystemMenu($hwnd, $false)
function HasCommand([uint32]$id) {
  return [MenuProbe]::GetMenuState($sys, $id, 0) -ne [uint32]::MaxValue
}
@{
  hash = (Get-FileHash -LiteralPath $p.Path -Algorithm SHA256).Hash.ToLowerInvariant()
  version = $p.MainModule.FileVersionInfo.FileVersion
  chrome = @{
    menu = [MenuProbe]::GetMenu($hwnd) -ne [IntPtr]::Zero
    system = ($style -band 0x80000) -ne 0 -and $sys -ne [IntPtr]::Zero
    caption = ($style -band 0xc00000) -eq 0xc00000
    minimize = ($style -band 0x20000) -ne 0 -and (HasCommand 0xf020)
    maximize = ($style -band 0x10000) -ne 0 -and (HasCommand 0xf030)
    close = (HasCommand 0xf060) -and (([MenuProbe]::GetMenuState($sys, 0xf060, 0) -band 3) -eq 0)
    dpi = [MenuProbe]::GetDpiForWindow($hwnd)
  }
} | ConvertTo-Json -Compress
