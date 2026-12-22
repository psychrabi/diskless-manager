# Boot-stage client identity from one shared Windows image

## Status

Accepted (opt-in per image)

## Context

Many clients boot one Windows image, so they share its computer name and rely on
DHCP. [ADR 0008](0008-offline-windows-personalization.md) renames a clone
offline through the Windows worker. It left per-client naming at boot open
because servicing each boot clone would slow the boot path, and it ruled out a
Linux hive editor. Not every server has a Windows worker.

Changing the name from a normal Windows service is too late: Windows has already
derived its active name and would need a restart.

## Decision

- iPXE already passes the client's settings to Windows in the iSCSI Boot
  Firmware Table (iBFT). The boot script now also sets the host name, so the
  server decides the name and no per-client disk write is needed.
- A small native program, `diskless-early-boot.exe`, runs from `BootExecute`,
  reads the table and writes the name and, if chosen, the address. It imports
  only `ntdll.dll`. Every failure skips that step and lets Windows start.
  Without a firmware table it writes nothing.
- The image carries the policy (name, address, gateway) in the registry. Both
  options are chosen when the tools are added; the static address is off by
  default.
- The tools are added on Linux to a job-owned clone with `ntfs-3g` and
  `hivexregedit`. This amends ADR 0008's "no Linux `hivexregedit` shortcut" for
  this operation only. The clone must be unmounted, without sessions and cleanly
  shut down. The hive is changed in a private copy, read back, given the original
  file's Windows permissions, and replaced atomically. The source image is never
  written.
- ntfs-3g gives new files full access for Everyone. Every file and directory the
  operation creates therefore gets an explicit descriptor: SYSTEM and
  Administrators may write, users may only read and run.

## Consequences

- One image gives every client its own name in the same boot, with no added
  server work at boot time.
- The static address is stored for the next boot; the current one uses the
  address from the firmware table. An image captured from a pinned client would
  give that address to others for one boot, so the option is off by default.
- Renaming skips domain members, because it would break their domain trust.
- `diskless-early-boot.exe` is unsigned, like the servicer. Code-integrity
  policies that require signed boot programs will block it. Windows then starts
  with the image's own name.
