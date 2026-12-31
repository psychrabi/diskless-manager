# ADR 0019: Keep adapted network cards for other Windows images

- **Status:** Accepted
- **Date:** 2027-01-01
- **Related:** ADR 0017 (changes become snapshots of their image), ADR 0018 (build images in a server virtual machine)

## Context

Windows boots over iSCSI only if the image already knows the PC's network card. Until now each card had to be added to each image by starting a PC with that card in WinPE, even when another image already booted it.

A boot test showed what "knows" means. An image with the card's driver set to start at boot and the model listed in the CriticalDeviceDatabase, but without the card's own device entry, stopped at the Windows logo without network traffic. Windows needs the entries `Enum\PCI\<instance>` and `Control\Class\{4d36e972-…}\NNNN`.

## Decision

The server keeps those two registry entries for each card in `saved_network_cards`, together with the card's hardware IDs and the checksum of its driver INF.

- Cards are read from the offline SYSTEM hive, so one reader serves both sources: a session's draft just before it is published, and any image snapshot an administrator chooses. Only wired PCI cards whose driver starts at boot are kept.
- An automatic save never replaces a stored card; a requested one does.
- WinPE adds a card, because DISM is needed to install its driver. The installer runs one offline adaptation per chosen card, imports the stored entries to a scratch key, and uses the same function that copies its own adapter. The card takes over the image's network interface, as adapted cards already do.
- Adding cards to an existing image can run in the server's virtual machine. It starts WinPE without the operator window.
- A card that is already in the image is left alone. A card that cannot be added fails the session, because the administrator asked for it.

## Consequences

- The verification boot uses the client's or virtual machine's own card. A saved card is prepared, not tested, until a PC with it starts.
- The device entry includes the card's PCI instance. Cards that report a serial number, such as Realtek's 2.5 GbE models, usually have the same instance in every PC. For others, the instance depends on the slot, so the same model in another mainboard may need its own entry.
- Cards added by the Super Client workflow are saved only on request, from the resulting snapshot.
