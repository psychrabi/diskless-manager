# A polling service with its own screen server for Linux clients

## Status

Accepted

## Context

Linux clients could only be controlled over SSH with stored credentials, and had
no remote screen. Current Ubuntu and Kubuntu desktops use Wayland, where VNC
servers such as x11vnc cannot see the screen. The desktops' own sharing asks the
user for permission and does not cover the sign-in screen.

## Decision

- Diskless Client is a separate program that asks the server for work every few
  seconds. Nothing on the client accepts control connections, and the check-in
  uses the trust the driver reports and Windows consoles already use: a live
  iSCSI session on the client's own target from the same address.
- SSH and screen sharing are desired states, applied again after every start,
  because many clients discard their disk changes.
- A power action is handed over at most once and expires after 20 seconds. If it
  is not picked up, it is withdrawn and the server uses SSH as before.
- The server can choose only from fixed actions. There is no command execution.
- A message to the user is such an action, on Linux and Windows. It is plain
  text that is only ever shown: one argument of a fixed notification call, with
  the desktop's markup escaped, or a Windows message box. It is handed over at
  most once, only to versions that say they can show it. The client answers with
  a receipt of fixed values, and only its "shown" counts as success: the desktop
  accepted it, not that somebody read it. Waiting messages live in the server's
  memory, so neither the database nor a backup holds the text, and it is not
  logged.
- The screen comes from the kernel's display planes and input goes through
  `uinput`. This works for every desktop and the sign-in screen. Buffers in a
  GPU-specific layout are read through the image's own EGL driver. The browser
  relay and console registration are those of the Windows console.
- Reading the screen runs in its own process, because a graphics driver may
  crash.

## Consequences

- Power actions need no credentials on clients that run the service.
- The user of the client gets no notice when an administrator watches.
- Only the first screen is shared, and only while it is switched on.
- We maintain a small VNC server instead of packaging one per distribution.
