<div align="center">

<img src="assets/logo.jpg" alt="Antigravity Mini Pet logo" width="96" style="border-radius: 20px;" />

# Antigravity Mini Pet (`agy-mini-pet`)

**Lightweight Native Windows Desktop Companion Plugin for Google Antigravity**

[![License: MIT](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square)](LICENSE)
[![Platform: Windows](https://img.shields.io/badge/platform-Windows%2010%20%2F%2011-0EA5E9?style=flat-square)](#quick-start)
[![Codex Pets Compatible](https://img.shields.io/badge/codex--pets-compatible-F59E0B?style=flat-square)](#prerequisites)

</div>

A native Rust (`Win32` layered window + embedded HTTP Sidecar + UDP hook forwarder) desktop pet plugin for **Antigravity**, compatible with Codex pet packs (`~/.codex/pets/`).

## Features

- **Native Win32 Layered Window**: Transparent per-pixel alpha rendering (`UpdateLayeredWindow`) with ~20 MB memory usage and zero browser/Electron overhead for the pet overlay.
- **Codex Pet Pack Compatible**: Automatically discovers pets installed via `npx codex-pets add <pet-id>` under `%USERPROFILE%\.codex\pets\` (`pet.json` + `spritesheet.webp` / `.png`).
- **Live Session Notification Bubble**:
  - Shows the active Antigravity session title (`annotations.title` / `state.summary`) and current tool or agent state.
  - Automatically adapts to Windows light/dark theme.
  - Positioned below the pet by default and flips above when near the bottom of the screen.
  - Persistent one-time notification semantics: stays visible until dismissed via the floating `×` button or clicked (dismissing/clicking a `Review` / completed notification returns the pet to `Idle`; other states keep their animation).
- **Interactive Controls**:
  - **Hover**: Loops the `Jumping` animation (`0.8x` speed).
  - **Drag**: Plays `RunningLeft` / `RunningRight` while dragging (preserving direction during pauses).
  - **Click Pet / Bubble**: Brings the Antigravity window to the foreground, waves, and dismisses the notification.
  - **Right-Click Menu & Antigravity Sidecar Panel**: Switch pet skins, adjust scale (`30%–180%`) and idle speed (`0.10x–2.00x`), toggle bubble / topmost / visibility, reset position, and preview states.

## Prerequisites

- Windows 10 / 11
- At least one Codex-format pet pack installed in `%USERPROFILE%\.codex\pets\`:
  ```powershell
  npx codex-pets add xiao-xiao-monthly-salary-meow
  ```

## Quick Start

### Option 1: One-Command Install (No Rust Required)

Downloads prebuilt binaries from GitHub Releases and installs into `%USERPROFILE%\.gemini\config\plugins\agy-mini-pet\`:

```powershell
irm https://raw.githubusercontent.com/jjun504/agy-mini-pet/main/install.ps1 | iex
```

### Option 2: Ask Antigravity / AI Agent to Install

Send this repository link to your agent:

> Install this Antigravity plugin from `https://github.com/jjun504/agy-mini-pet` by running `irm https://raw.githubusercontent.com/jjun504/agy-mini-pet/main/install.ps1 | iex` and enabling `agy-mini-pet`.

### Option 3: Build from Source

Requires the [Rust toolchain](https://rustup.rs/) (`cargo`):

```powershell
git clone https://github.com/jjun504/agy-mini-pet.git
cd agy-mini-pet
.\install.ps1
```

After installation, restart or reload Antigravity and open **Antigravity Mini Pet** from the Extensions/Sidecar panel in the top-right corner.

## Architecture

- `src/main.rs`: Single-instance guard (`CreateMutexW`), Sidecar HTTP server bootstrap, UDP event listener (`127.0.0.1:47891`), and `ConversationService` session title lookup.
- `src/bin/agy-mini-pet-hook.rs`: Console-subsystem hook forwarder for Antigravity (`SessionStart`, `PostInvocation`, `PreToolUse`, `PostToolUse`, `Stop`).
- `src/pet.rs`: Codex pet pack discovery, WebP/PNG spritesheet slicing, Lanczos3 scaling, premultiplied BGRA conversion, and lightweight PNG thumbnail generation.
- `src/state.rs`: Animation state machine and frame timing table.
- `src/win32_ui.rs`: Win32 layered window, GDI bubble rendering, cursor hover/drag handling, and Antigravity window focus helper.
- `src/sidecar.rs`: Embedded HTTP server + Sidecar control panel UI.

## License & Acknowledgments

- Licensed under the [MIT License](LICENSE).
- Bubble design and Antigravity window focus behavior inspired by [Lumidarin/agy-capsule](https://github.com/Lumidarin/agy-capsule) (MIT License).
- Compatible with the public `~/.codex/pets/` spritesheet layout (`pet.json` + `spritesheet.webp`) and frame timing conventions documented in [openai/codex](https://github.com/openai/codex) (Apache-2.0 License). No source code from `openai/codex` is redistributed in this repository.
