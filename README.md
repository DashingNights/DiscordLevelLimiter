# LevelLimiting

LevelLimiting is a Windows tray app that evens out the voices in a Discord call. A loud friend and a quiet friend come out at a similar level, because the app runs the call audio through a noise gate, an EQ, a compressor, and a limiter before you hear it. The app adds 30 to 50 ms of delay.

![LevelLimiting window](docs/screenshot.png)

## Requirements

- Windows 11. The "Discord (direct)" input uses Windows' per-process audio capture, which Microsoft documents for Windows 10 build 20348 and later.
- The Discord desktop app.
- An output device for Discord that you do not listen to. The next section explains why.

## How the audio is routed

Discord plays two kinds of sound from two different processes, and only one of them follows Discord's **Speaker** setting (User Settings, Voice & Video, Output Device). The diagram shows an example setup. Your listening device can be anything you hear, such as headphones, speakers, or a Voicemeeter input that a mixer routes on to them.

```mermaid
---
title: Example setup
---
flowchart LR
    subgraph Discord
        V[Voice process<br/>call audio]
        H[Audio helper<br/>clicks, notifications, ringing]
    end
    V -->|Discord's Speaker setting| D[Unheard device<br/>❌ nobody listens]
    V -.->|LevelLimiting copy| L[LevelLimiting<br/>gate, EQ, compressor, limiter]
    L -->|LevelLimiting's Play to| Y[Your listening device]
    H -->|Windows default playback device| Y
```

The voice of the call comes from Discord's voice process. LevelLimiting copies that audio straight from the process, whichever device Discord plays it to, and plays the processed copy to the device you pick under **Play to**. The copy does not silence the original, which means that Discord still plays its own unprocessed voice to the Speaker device. If you can hear that device, every voice arrives twice, once raw and once processed 30 to 50 ms later, and sounds like an echo. Discord's Speaker must therefore be a device you do not listen to.

Interface sounds, such as the mute click, notifications, and the ringing of an incoming call, come from a separate Discord audio helper. That helper plays to the Windows default playback device and ignores the Speaker setting. As a result, interface sounds reach you once and unprocessed, whatever you choose in LevelLimiting.

Two kinds of device work as the unheard device:

- **VB-CABLE**, a free virtual audio cable from VB-Audio. Download it from [vb-audio.com/Cable](https://vb-audio.com/Cable/), run `VBCABLE_Setup_x64.exe` as administrator, click **Install Driver**, and restart Windows. It adds a playback device called "CABLE Input (VB-Audio Virtual Cable)". VB-CABLE is donationware by VB-Audio and is not part of this project.
- **A Voicemeeter input strip routed nowhere**, for people who already use Voicemeeter. Set Discord's Speaker to an input you do not otherwise use, such as "Voicemeeter AUX Input", and turn off every bus button (A1, A2, B1, and the rest) on that strip.

Do not pick "Windows Default" as Discord's Speaker when LevelLimiting plays to that same default device, because you would then hear every voice twice.

## Setup

1. Download `LevelLimiting-<version>.zip` from [Releases](https://github.com/DashingNights/DiscordLevelLimiter/releases) and extract it to a folder of your own, for example `%LOCALAPPDATA%\Programs\LevelLimiting`.
2. Run `LevelLimiting.exe`. The app is not code-signed, so Windows SmartScreen may show "Windows protected your PC". Click **More info**, then **Run anyway**.
3. In Discord, open User Settings, then Voice & Video, and set **Output Device** to your unheard device from the section above, for example "CABLE Input (VB-Audio Virtual Cable)".
4. In LevelLimiting, set **Discord audio from** to "Discord (direct)".
5. Set **Play to** to the device you listen to, such as your headphones, or "Voicemeeter Input" if you use Voicemeeter.
6. Join a call. The **In** and **Out** meters move when someone speaks.

If VB-CABLE is missing while the input is "Discord (direct)", the app shows a reminder with a **Get VB-CABLE** button that opens the download page. You can ignore the reminder if you use a Voicemeeter strip in its place.

The app also accepts any recording device as its input. For example, Discord can play to "CABLE Input" while LevelLimiting reads "CABLE Output". The direct input has less delay, because the cable adds its own buffer.

## Using the app

- **EQ presets** set the low cut, the shelves, and the mid band in one click. Every point on the curve can be dragged afterwards.
- **Gate** silences the call between words, below its threshold. **Compressor** brings loud voices down towards quiet ones, and **Makeup** raises the result. **Limiter** stops anything from going above its ceiling. **Output** sets the final level.
- **Bypass** passes the audio through unprocessed, with the same delay, so you can compare the two.
- **Settings** has Start with Windows, Start minimised to tray, Close button sends to tray, and the output buffer size.

Closing the window sends the app to the tray when "Close button sends to tray" is on. To quit, right-click the tray icon and choose **Quit**. The settings are saved in `%APPDATA%\LevelLimiting\config.json`.

## Uninstall

1. Open LevelLimiting, open **Settings**, and turn off **Start with Windows**. This removes the app's entry from the list of apps that start at sign-in.
2. Right-click the LevelLimiting tray icon and choose **Quit**.
3. In Discord, open User Settings, then Voice & Video, and set **Output Device** back to the device you listen to. Discord's voice would otherwise keep going to the unheard device, and you would hear nothing in calls.
4. Delete the folder you extracted the app into.
5. Delete the settings folder. Press Win+R, enter `%APPDATA%\LevelLimiting`, and delete that folder.

If you deleted the app before step 1, the start-up entry stays behind. It is harmless, but you can remove it by running this command in PowerShell:

```powershell
Remove-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name LevelLimiting
```

LevelLimiting installs no driver and makes no other changes to Windows. If you installed VB-CABLE only for this app and want it removed as well, run `VBCABLE_Setup_x64.exe` from the VB-CABLE download as administrator, click **Remove Driver**, and restart Windows.

## Building from source

The app is written in Rust. With a Rust toolchain installed, run:

```powershell
cargo build --release
```

The release zip is built by `scripts\package.ps1`. `DESIGN.md` describes how the audio engine, the DSP chain, and the interface work.

## License

LevelLimiting is released under the MIT License, which allows anyone to use, copy, modify, and distribute it as long as the copyright notice is kept. The full text is in [LICENSE](LICENSE). VB-CABLE and Voicemeeter are separate products by VB-Audio under their own licences, and neither is included in this project.
