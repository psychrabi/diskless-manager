# One screen server for Windows and Linux clients

## Status

Accepted

## Context

Windows clients ran UltraVNC, which the server downloaded, added to images and
configured at each boot. Linux clients already had a small VNC server of their
own in Diskless Client. The app could also open a FreeRDP window on the server's
desktop, which only someone at the server could see.

## Decision

- Diskless Client for Windows serves the screen itself. The VNC protocol and
  viewer handling are the same source files as on Linux; only reading the screen
  and typing differ.
- A service owns the password and the registration. The screen is read by a
  separate process in the session on the monitor, because services cannot see
  the desktop. It runs as SYSTEM, which the sign-in screen requires.
- The screen is read with GDI, as UltraVNC was configured to do. It works on
  every graphics adapter, including basic display drivers.
- WinPE keeps UltraVNC, which is injected at boot and needs no change to images.
- The FreeRDP feature is removed. The browser console is the only remote control.

## Consequences

- New images need no third-party screen program. Older images keep working,
  because the server still offers them the UltraVNC files.
- Only the main monitor is shown. Exclusive full-screen programs show as black.
- Windows ignores Ctrl+Alt+Del and Windows+L when a program sends them.
- Signing out ends the session, so the viewer has to connect again.
- Remote control is for administrators only.
