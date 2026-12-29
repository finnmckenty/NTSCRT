NTSCRT for Windows (preview)
============================

REQUIREMENTS: 64-bit Windows 10 or 11, and a graphics card with DirectX 12
or Vulkan and a current driver (most PCs made since about 2015). 8 GB of
memory or more recommended. Older graphics cards may show no preview or not
start; NTSCRT says so when it can't run on a PC's graphics hardware.

Unzip the folder anywhere and run ntscrt.exe. It isn't code-signed yet, so
Windows may say it protected your PC: click More info, then Run anyway.
Keep the folders next to it: shaders\ (the RetroArch CRT
shaders), presets\ (the bundled looks) and licenses\.

Open a picture (PNG, JPEG, HEIC) or a video (MP4/MOV) with Open... or by
dropping it on the window (HEIC needs Microsoft's free HEIF Image
Extensions from the Microsoft Store), shape the look in the sidebar, and use Export... for PNG, MP4 or GIF.
Preset > Load/Save reads and writes the same look files as the Mac app.

Claude and other AI apps: Help > Connect to Claude... lets Claude Desktop
or Claude Code preview, render and save looks with NTSCRT (its MCP server,
ntscrt.exe mcp). Extract this folder somewhere it can stay first.

Command line: in a terminal, run ntscrt-cli.exe from this folder, e.g.
  ntscrt-cli render clip.mp4 -o out.mp4 --look "90s VHS bootleg"
ntscrt-cli help lists the options; describe and looks list the controls.

If the preview stays black, or NTSCRT closes or restarts by itself: Help >
Graphics... switches between DirectX 12, Vulkan and OpenGL. If something
goes wrong, the details are in %LOCALAPPDATA%\NTSCRT\crash.log.

This is an early build of the Windows port: every feature of the Mac app
except ProRes export. NTSCRT is free software under the GNU GPL, version 3 or later (LICENSE); the shaders and libraries
it carries keep their own licenses (THIRD_PARTY_NOTICES.md, licenses\).

If Windows freezes or shuts down while using NTSCRT, do not reproduce it.
Help > Graphics > Software (DirectX WARP) avoids hardware rendering and
uses software video encoding. It is slower. To start in this mode without
opening the app, put software on the first line of
%LOCALAPPDATA%\NTSCRT\graphics.txt. Automatic uses it for the Intel UHD
8086:a721 driver 32.0.101.7095 when it is the only hardware adapter (#41).
