# ADR 0018: Build Windows images in a virtual machine on the server

- **Status:** Accepted
- **Date:** 2027-01-01
- **Related:** ADR 0005 (verified image factory)

## Context

Every image factory session belongs to a client, because WinPE runs on a PC and a normal boot of that PC proves the result. Building a first image therefore needed a spare PC, although the server can run a virtual machine.

## Decision

A server build registers a temporary client for a libvirt virtual machine and runs an ordinary factory session on it. The machine network-boots over the server's bridge, so DHCP, PXE, iSCSI and the verification report are the same as for a real PC.

- The session rules do not know about the machine. A watcher compares the session's state with the machine's power every five seconds and switches it on or off, as a person would.
- `server_image_builds` records the machine and its client. Both are removed when the session has closed. Cancelling closes the session by itself; a failed session stays until an administrator has read and cleared it.
- libvirt owns the process, so a server restart does not kill the machine or lose track of it.
- One build runs at a time, limited by memory.

## Consequences

- Verification proves that the image boots on an e1000e network card. Real PCs with other cards may still need an adaptation.
- The server's client address must be on a network bridge, and its DHCP service must be managed by Diskless Manager.
- The temporary client is visible in the client list during a build.
- Automated tests use a fake machine host.
