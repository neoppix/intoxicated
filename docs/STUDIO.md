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
between 2.7 and 2.8 GB. A large place from Roblox's servers opened and played
with graphics at level 21, using about 4.4 GB.

Studio renders with Vulkan on the graphics card, checked in its log and with
`nvidia-smi pmon`. On a real desktop at 3440x1440 and graphics level 21 a
playtest with 2500 parts ran at 60 frames per second, 1% low 57, and with 600
more falling at 60, 1% low 52. Whether it goes above 60 was not tested.

## AI clients (MCP)

Studio comes with an MCP server, `StudioMCP.exe`. It runs on the same runtime.

1. In Studio, open MCP on the home page and turn on "Enable Studio as MCP
   server". This also turns on "Data access", which gives Roblox your prompts;
   turn that off again if you do not want it.
2. Add the server to the client:

```sh
codex mcp add roblox -- intoxicated-studio --mcp
claude mcp add roblox -- intoxicated-studio --mcp
```

3. Open a place. Studio connects within a few seconds of the client starting.

A client can change the open place, so save first. Tested with Codex 0.173.0
and Claude Code 2.1.337: running Luau and reading the result. Tested with a
small client of our own: pictures of the viewport, starting and stopping a
playtest, walking the character, and two clients at once. The first client
hosts the connection for the others; when it quits, a call that another one is
waiting for at that moment gets no answer.

The other tools, such as those that generate meshes and textures or upload
files, were not tried.

## Missing

- The MCP server's usage reports to Roblox: Windows' certificate check is not
  implemented, so that connection is refused. Its tools do not need it.

- Microphone input and the list of devices changing while Studio runs.
- Video, Direct3D, and pages inside Studio that need WebView2.
- Native Windows menus, and moving files to the trash.
- Roblox's crash reporter is not started.
- Everything a report names as not implemented. Please open an issue with it.

## Finding problems

| Variable | Effect |
| --- | --- |
| `INTOXICATED_STUDIO_LOG=file` | writes the log there |
| `INTOXICATED_STUDIO_TRACE=a,b` | traces areas: `modules`, `missing`, `files`, `window`, `paint`, `cursor`, `mouse`, `vulkan`, `audio`, `dialog`, `com`, `process` |
| `INTOXICATED_STUDIO_CONTROL=path` | a socket that takes test input, see `src/win/control.rs` |
