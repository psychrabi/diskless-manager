# ADR 0020: Keep iSCSI as the main disk protocol and NVMe/TCP as an experiment

- **Status:** Proposed
- **Date:** 2027-01-01
- **Related:** ADR 0007 (bounded boot handoff)

## Context

Windows clients can boot over iSCSI or, as an experiment, over NVMe/TCP. Both were measured to decide which one to develop further.

Measured on 2027-01-01 with one physical client (Ryzen 9 7940HS, Realtek RTL8125) booting Windows 11 from a server with an i5-8500 and a ZFS pool on one NVMe SSD. Client, switch and server were linked at 1 Gbit/s. The load was the engine and arguments of CrystalDiskMark 9.0.3 on a 1 GiB file. Volumes used 128K blocks.

| Test | iSCSI | NVMe/TCP with the settings below |
| --- | --- | --- |
| Sequential read / write, queue 8 | 116 / 118 MB/s | 115 / 117 MB/s (without the settings) |
| 4K read, queue 1 | 4453 IOPS | 4161 to 4581 IOPS |
| 4K write, queue 1 | 3824 IOPS | 3971 to 4216 IOPS |
| 4K read, queue 32 | 27378 IOPS | 25095 to 25527 IOPS |
| 4K write, queue 32 | 21995 IOPS | 27412 to 27673 IOPS |
| Server CPU during the 4K tests | 32 to 35% | 57% |

The 4K values are medians from a loop of 4-second runs. NVMe ranges cover two boots, iSCSI is the better of two boots. Single runs varied by 10 to 20%.

### Settings that helped NVMe/TCP

| Server setting | 4K read, queue 1 |
| --- | --- |
| None | 3107 to 3121 IOPS |
| `nvmet_tcp` `idle_poll_period_usecs` = 500 | 3780 to 3963 IOPS |
| CPU wake-up limited to 20 µs | 3600 to 3605 IOPS |
| Both | 4161 to 4581 IOPS |

The manager sets the first one when it exports a disk. It holds the second one while only NVMe clients are connected, because it lowered iSCSI reads at queue 1 from 4453 to 3711 IOPS.

### Tried without a clear gain

- iSCSI `InitialR2T=No`, `FirstBurstLength=262144`, `MaxBurstLength=1048576` and
  a command window of 256, with the matching Windows registry values.
- `TcpAckFrequency=1` and `TCPNoDelay=1` in Windows, for either protocol.

### Not measured

Several clients at once, 16K volume blocks (now the default for new images), and reads that miss the server's memory cache.

## Decision

- iSCSI stays the main protocol. On a 1 Gbit/s network NVMe/TCP wins only at random writes with a deep queue. It also needs a test-signed driver and Secure Boot off.
- NVMe/TCP stays behind its experimental setting. Compare again on a faster network.
- The iSCSI transfer settings keep their kernel defaults.
