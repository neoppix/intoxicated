# Changelog

## Unreleased

- Experimental ray tracing (`--features rt`): reflections, sun shadows and
  indirect light. Reflections also show what the camera has never looked at,
  in games that draw a shadow map of the sun.
- Reflections remember what a quick look around has shown, also at low frame
  rates.
- Ray-traced reflections with coarse blocks (the soft look) take a third less
  time to bring to full resolution.
- Build tools: your own shapes and models (GLB, OBJ, STL) in the picture,
  seen by you alone and saved per game.
- A menu in game on Delete for every effect, a frame rate to hold, a sky of
  your own, and an off and on comparison copied to the clipboard.
- Sharp shadows of whoever walks no longer break up into squares.
- Reflections no longer wander in blotches over fences far off.
- Sharpening evens out the faint stripes the game's light leaves on plain
  walls (`INTOXICATED_SHARPEN_SMOOTH_LIGHT=0` turns that off).
- Add a server list with private servers and their settings. A click on an
  experience's servers used to open the browser and leave an empty page in
  the app.
- Fix a crash with the Potato preset: `FIntSSAOMipLevels` at 0 crashed the
  game when the graphics quality rose, by hand or at Roblox's settings reload
  every two minutes. The client now never sends less than 1.

## v0.1.0-alpha.1

First source pre-release of Intoxicated for FreeBSD 14.4-RELEASE amd64.
The client runs the Android x86-64 engine with X11 input, Vulkan graphics
and OSS audio. The launcher fetches and verifies Roblox separately.

- Create the cache on first launch and share one download across profiles.
- Reject failed extraction, restore the previous build if replacement fails
  and select the asset archive when the engine is delivered separately.
- Resolve `ALooper_wake` and `fgetc` for Roblox 2.749.1427.
- Recover missing X11 key releases while the window stays focused.
- Let one-shot macros finish, cancel playback on focus loss and limit
  repeat frequency and queued work.

See the [installation instructions](README.md#build-the-alpha) and
[known limitations](README.md#known-limitations).
