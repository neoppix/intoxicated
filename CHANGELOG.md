# Changelog

## Unreleased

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
