# Roblox Studio

`crates/intoxicated-studio` runs the unmodified Windows build of Roblox Studio
in a native FreeBSD process. No Wine, no linuxulator, no macOS build.

## How it works

- **Loader.** The program and its DLLs are mapped as Windows would map them.
  Microsoft's C and C++ runtimes and Studio's Qt come from Roblox's packages
  and run as they are.
- **Windows functions.** Written in Rust under `src/dll` and `src/win`. A call
  from Studio goes straight to the function. Only functions that call back
  into Studio, raise exceptions or are traced pass through a few instructions
  of assembly (`src/abi.rs`).
- **Fidelity.** Each function is declared `full`, `partial` or `optional`,
  with the reason. One that nobody wrote stops the program with a report that
  names it, so that nothing goes wrong in silence.
- **Graphics.** Studio's own Vulkan renderer on the system's Vulkan driver
  (`src/vulkan.rs`). Studio is told to use it by a flag the launcher writes.
- **Windows.** Real X11 windows. Menus have transparent shadows under a
  compositor. Without one they are cut to their outline.
- **Sound.** The Windows audio interface over `/dev/dsp` (`src/dll/audio.rs`).
- **Files.** Drive `C:` is in `~/.local/share/intoxicated/studio`, `Z:` is the
  whole file system. Opening and saving use zenity or kdialog.
- **Signing in.** Studio's own sign-in, unchanged. The browser hands the
  result back through a `roblox-studio-auth:` link.

## Tested

FreeBSD 14.4, Ryzen 7 5700G, RTX 4070 Ti, Studio 0.751.0.7511605, on a virtual
X display with i3: starting, a new Baseplate, camera, making,
moving, turning and deleting parts, the command bar, server scripts, saving to
a file, opening it after a restart, playing (walking, jumping, touching parts,
falling blocks), stopping. One playtest ran for ten minutes. Signing in was
tested on a real desktop. Memory stayed
between 2.7 and 2.8 GB.

Not measured: frame rate. The virtual display copies every picture through the
CPU, which is far slower than a real screen.

## Missing

- Microphone input and the list of devices changing while Studio runs.
- Video, Direct3D, and pages inside Studio that need WebView2.
- Native Windows menus, and moving files to the trash.
- Roblox's crash reporter is not started.
- Everything a report names as not implemented. Please open an issue with it.

## Finding problems

| Variable | Effect |
| --- | --- |
| `INTOXICATED_STUDIO_LOG=file` | writes the log there |
| `INTOXICATED_STUDIO_TRACE=a,b` | traces areas: `modules`, `missing`, `files`, `window`, `paint`, `cursor`, `vulkan`, `audio`, `dialog`, `com`, `process` |
| `INTOXICATED_STUDIO_CONTROL=path` | a socket that takes test input, see `src/win/control.rs` |
