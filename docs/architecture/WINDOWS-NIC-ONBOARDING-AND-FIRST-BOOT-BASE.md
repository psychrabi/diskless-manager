# Windows NIC onboarding and first-boot base retention

## Phase 1. Onboard the exact Windows boot NIC

WinPE already finds the physical adapter that routes to the inventory server.
Extend its report to carry that adapter's PnP instance ID separately from its
hardware and compatible IDs. Keep existing reports valid. Show the observed
instance in boot diagnostics. Treat preboot inventory as a hint and require an
authenticated administrator to select it for servicing.

Use the existing Windows servicing clone workflow. Resolve the driver from the
selected, validated package using hardware IDs. Register the reported instance
with Windows Plug and Play in a Windows maintenance boot, then check the bound
service against the selected package and verify its network-boot flags. Keep
offline CriticalDeviceDatabase arming as part of the existing pipeline. Scope
the maintenance boot and write access to the clone. A missing instance ID,
failed registration, or wrong driver must prevent a successful onboarding
result. Publish via the existing verified-image path.

## Phase 2. Keep first-boot setup per client

Make retention opt-in for nonpersistent clients. Reuse the normal OS report
and server-side session corroboration. Tie completion to the designated client,
its storage identity, and the source image version. A report records readiness
for a checkpoint. It does not authorize snapshotting a running client.

After the client shuts down cleanly and its iSCSI session is confirmed absent,
take a snapshot of its private writeback under the existing mutation lock.
Journal snapshot creation and selection so a restart can reconcile either step.
Later offline resets restore that private baseline. A source image change
invalidates the old baseline. Do not use recursive rollback to discard unknown
snapshots. Preserve the client dataset and recovery record on any failed cleanup.

## Hardware acceptance

Use a disposable UEFI PXE client with a PCI NIC absent from a disposable
Windows golden. Use an isolated test network, private storage, and the
existing Windows reporting setup. Record the NIC instance ID, selected INF,
bound service, Windows build, and tested image revision.

1. Collect WinPE inventory. Onboard on a servicing clone. Confirm the source
   golden was untouched. Boot the clone on the actual PXE client and collect
   a normal OS report from the expected iSCSI target.
2. Enable first-boot retention for the disposable client. Create a setup
   marker, report completion, and shut down cleanly. Boot again and confirm
   the setup marker persists. Add a session-only marker, shut down, and
   verify the next boot keeps only the setup marker.
3. Verify an active iSCSI session blocks checkpointing and reset. Interrupt
   one checkpoint between snapshot creation and selection and verify recovery
   on retry. Switch the client to a new image revision and verify the old
   baseline is ineligible.

Hold merge until the runtime changes and this hardware evidence are present.
