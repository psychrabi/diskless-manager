import { listBootTests } from "@/api/modules/networkDrivers";

// Never export the request, raw registry data, worker paths or service credentials.
export async function windowsBuildReport(result) {
  const { preparation, revision, image, snapshot, staging } = result;
  const plan = preparation.boot_arm?.plan;
  const tests = [];
  let evidence = "not_applicable";
  if (preparation.committed && revision?.id && image?.id && snapshot?.name &&
      revision.revision_image_id === image.id) {
    try {
      evidence = "no_matching_test";
      for (const test of await listBootTests(revision.id)) {
        if (test.revision_id === revision.id && test.candidate_image_id === image.id &&
            test.candidate_snapshot === `${image.name}@${snapshot.name}`) {
          tests.push({ revision: revision.id, status: test.status, result_at: test.result_at });
          evidence = "recorded";
        }
      }
    } catch {
      evidence = "unavailable";
    }
  }
  return {
    schema_version: 1,
    generated_at: new Date().toISOString(),
    revision_id: revision?.id, driver_set_hash: revision?.driver_set_hash,
    image: image?.name, snapshot: snapshot?.name,
    committed: preparation.committed, image_index: preparation.image_index,
    drivers_added: preparation.drivers_added,
    updates: preparation.update_packages ?? [], staging,
    active_control_set: plan?.active_control_set,
    nic_services: plan?.selected_nic_services ?? [],
    bindings: (plan?.boot_nic_bindings ?? []).map((binding) => ({
      state: binding.state, services: binding.class_binding_services,
      planned_critical_device: binding.planned_critical_device_database,
    })),
    registry: {
      applied: preparation.boot_arm?.applied ?? false,
      planned_changes: plan?.changes?.length ?? 0,
      service_starts: (plan?.changes ?? []).filter(({ key, name, value }) =>
        key.toLowerCase().includes("\\services\\") && name === "Start" && value.type === "dword"
      ).map(({ key, value }) => ({ service: key.split("\\").at(-1), start: value.value })),
    },
    warnings: [...(plan?.warnings ?? []), ...(preparation.personalization?.warnings ?? [])],
    cold_boot_validated: false,
    boot_test_evidence: evidence, tests,
  };
}

export async function downloadWindowsReport(result) {
  const report = await windowsBuildReport(result);
  const url = URL.createObjectURL(new Blob([JSON.stringify(report, null, 2)], { type: "application/json" }));
  const link = document.createElement("a");
  link.download = "windows-preparation.json";
  link.href = url;
  document.body.appendChild(link);
  try {
    link.click();
  } finally {
    link.remove();
    URL.revokeObjectURL(url);
  }
}
