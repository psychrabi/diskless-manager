import { render, screen, waitFor, fireEvent } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import WindowsServicingModal from "./WindowsServicingModal";
const mocks = vi.hoisted(() => ({ catalog: vi.fn(), capabilities: vi.fn(), prepare: vi.fn(), success: vi.fn(), error: vi.fn(), confirm: vi.fn() }));
vi.mock("@/api/modules/images", () => ({ listMasters: async () => [{id:"win",name:"diskless/image-disk/windows11",os_type:"windows",status:"ready",snapshots:[{name:"installed"}]}], getDriverReadiness: async () => ({image_id:"win",latest_ready_revision:{id:"rev-ready-1"},candidate_count:1,failed_count:0}) }));
vi.mock("@/api/modules/networkDrivers", () => ({listNetworkDrivers: async () => [{id:"netkvm",name:"VirtIO Ethernet"}], listDriverRevisions: async () => [{id:"rev-candidate-1",status:"awaiting-test"}], listBootTests: async () => [{id:"test-1",status:"candidate"}]}));
vi.mock("@/api/modules/windowsServicing", () => ({getRemoteWindowsServicingCapabilities: mocks.capabilities, prepareWindowsImageManaged: mocks.prepare, prepareWindowsImageRemote: vi.fn(), prepareWindowsImageRemoteCatalog: mocks.catalog}));
vi.mock("@/store/useToastStore", () => ({useToastStore: () => ({success:mocks.success,error:mocks.error})}));
vi.mock("@/store/useAppStore", () => ({useAppStore: (selector) => selector({appConfig:{settings:{windows_servicing:{driver_install_strategy:"offline_dism"}}}})}));
vi.mock("@/contexts/confirmDialog", () => ({useConfirm: () => mocks.confirm}));
beforeEach(() => {
  vi.clearAllMocks();
  mocks.capabilities.mockResolvedValue({available:true,elevated:true,platform:"windows",protocol_version:2,iscsi_volume_servicing:true});
  mocks.confirm.mockResolvedValue(true);
  mocks.prepare.mockResolvedValue({preparation:{committed:true,drivers_added:1},image:{name:"windows11-serviced"},snapshot:{name:"serviced-test"},staged_package_count:1,uploaded_bytes:100,staging_cleanup_succeeded:true});
});
async function fillForm() {
  fireEvent.change(screen.getByLabelText("Windows host"),{target:{value:"192.168.123.10"}});
  fireEvent.change(screen.getByLabelText("SSH username"),{target:{value:"diskless"}});
  fireEvent.click(screen.getByRole("button",{name:"Check Worker"}));
  await screen.findByText(/Ready · windows/);
  await screen.findByText("diskless/image-disk/windows11");
  fireEvent.change(screen.getByLabelText("Source Windows image"),{target:{value:"win"}});
  fireEvent.change(screen.getByLabelText("Source snapshot"),{target:{value:"installed"}});
  fireEvent.change(screen.getByLabelText("New image name"),{target:{value:"windows11-serviced"}});
  fireEvent.change(screen.getByLabelText("Server iSCSI address"),{target:{value:"192.168.123.1"}});
  fireEvent.click(await screen.findByRole("checkbox",{name:/VirtIO Ethernet/}));
}
it("services a selected managed snapshot and refreshes images after saving",async () => {
  const onPrepared=vi.fn();
  render(<WindowsServicingModal isOpen onPrepared={onPrepared}/>);
  await fillForm();
  fireEvent.click(screen.getByRole("button",{name:"Prepare and Commit"}));
  await waitFor(() => expect(mocks.prepare).toHaveBeenCalledWith(expect.objectContaining({host:"192.168.123.10",image_id:"win",source_snapshot:"installed",new_name:"windows11-serviced",portal:"192.168.123.1",driver_ids:["netkvm"],commit:true})));
  // The server fills in the address; this page's own may be HTTPS.
  expect(mocks.prepare.mock.calls[0][0]).not.toHaveProperty("report_server_url");
  expect(await screen.findByText(/Saved windows11-serviced@serviced-test/)).toBeInTheDocument();
  expect(onPrepared).toHaveBeenCalledOnce();
});
it("shows when the server needs a report server URL",async () => {
  mocks.prepare.mockRejectedValue(new Error("enter a Report server URL in System Settings"));
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  fireEvent.click(screen.getByRole("button",{name:"Prepare and Commit"}));
  await waitFor(() => expect(JSON.stringify(mocks.error.mock.calls)).toContain("Report server URL"));
});
it("submits the selected NIC installation strategy for managed image preparation", async () => {
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  fireEvent.change(screen.getByLabelText("Windows NIC installation strategy"), {
    target: { value: "nexboot_boot_time" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Dry Run" }));
  await waitFor(() => expect(mocks.prepare).toHaveBeenCalledWith(
    expect.objectContaining({ driver_install_strategy: "nexboot_boot_time" }),
  ));
});
it("allows managed catalog builds without manual driver selections",async () => {
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  fireEvent.click(screen.getByRole("checkbox",{name:/VirtIO Ethernet/}));
  expect(screen.getByRole("button",{name:"Prepare and Commit"})).toBeEnabled();
  fireEvent.click(screen.getByRole("button",{name:"Prepare and Commit"}));
  await waitFor(() => expect(mocks.prepare).toHaveBeenCalledWith(expect.objectContaining({driver_ids:[]})));
});
it("keeps the reporter URL out of managed dry-run requests",async () => {
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  fireEvent.click(screen.getByRole("button",{name:"Dry Run"}));
  await waitFor(() => expect(mocks.prepare).toHaveBeenCalledWith(expect.objectContaining({commit:false})));
  expect(mocks.prepare.mock.calls[0][0]).not.toHaveProperty("report_server_url");
});it("requires a helper that supports managed volumes",async () => {
  mocks.capabilities.mockResolvedValue({available:true,elevated:true,platform:"windows",protocol_version:2});
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  expect(screen.getByRole("button",{name:"Prepare and Commit"})).toBeDisabled();
  expect(screen.getByRole("alert")).toHaveTextContent("Update the Windows helper");
  expect(mocks.prepare).not.toHaveBeenCalled();
});

it("sends an opt-in identity and network plan for a managed clone",async () => {
  mocks.capabilities.mockResolvedValue({available:true,elevated:true,platform:"windows",protocol_version:3,iscsi_volume_servicing:true,personalization:true});
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  fireEvent.change(screen.getByLabelText("Computer name"),{target:{value:"pc-lab-07"}});
  fireEvent.click(screen.getByRole("checkbox",{name:/Switch static IPv4 interfaces to DHCP/}));
  fireEvent.click(screen.getByRole("checkbox",{name:/Clear inherited drive letters/}));
  fireEvent.click(screen.getByRole("button",{name:"Dry Run"}));
  await waitFor(() => expect(mocks.prepare).toHaveBeenCalledWith(expect.objectContaining({
    personalization:{
      computer_name:"pc-lab-07",
      convert_static_ipv4_to_dhcp:true,
      clear_stale_drive_letters:true,
    },
    commit:false,
  })));
});
it("omits personalization when no plan is selected and blocks invalid names",async () => {
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  fireEvent.click(screen.getByRole("button",{name:"Dry Run"}));
  await waitFor(() => expect(mocks.prepare).toHaveBeenCalled());
  expect(mocks.prepare.mock.calls[0][0]).not.toHaveProperty("personalization");

  fireEvent.change(screen.getByLabelText("Computer name"),{target:{value:"pc_lab"}});
  expect(screen.getByRole("alert")).toHaveTextContent("letters, digits and hyphens");
  expect(screen.getByRole("button",{name:"Prepare and Commit"})).toBeDisabled();
  expect(screen.getByRole("button",{name:"Dry Run"})).toBeDisabled();
});
it("requires a worker that advertises personalization when a plan is set",async () => {
  render(<WindowsServicingModal isOpen/>);
  await fillForm();
  fireEvent.change(screen.getByLabelText("Computer name"),{target:{value:"pc-lab-07"}});
  expect(screen.getByRole("alert")).toHaveTextContent("does not support personalization");
  expect(screen.getByRole("button",{name:"Prepare and Commit"})).toBeDisabled();
});
it("shows driver revision readiness for the selected image", async () => {
  render(<WindowsServicingModal isOpen/>);
  await screen.findByText("diskless/image-disk/windows11");
  fireEvent.change(screen.getByLabelText("Source Windows image"),{target:{value:"win"}});
  expect(await screen.findByTestId("driver-readiness")).toHaveTextContent(/Latest tested revision: rev-read/);
  expect(await screen.findByText(/Candidate rev-cand.*: boot test candidate/)).toBeInTheDocument();
});

it("blocks invalid update hashes and sends a reviewed WIM update to the worker", async () => {
  mocks.capabilities.mockResolvedValue({ available: true, elevated: true, platform: "windows", wim_updates: true, iscsi_volume_servicing: true });
  mocks.catalog.mockResolvedValue({ preparation: { committed: false, drivers_added: 1, update_packages: [{ file: "kb.msu" }] } });
  render(<WindowsServicingModal isOpen />);
  await fillForm();
  const change = (label, value) => fireEvent.change(screen.getByLabelText(label), { target: { value } });
  change("Image source", "wim");
  change("WIM image path on worker", "C:\\Images\\install.wim");
  fireEvent.click(screen.getByText("Add update package"));
  change("Update folder on worker", "C:\\Updates");
  change("File name", "kb.msu");
  const dryRun = screen.getByRole("button", { name: "Dry Run" });
  expect(dryRun).toBeDisabled();
  change("Expected SHA-256", "a".repeat(64));
  fireEvent.click(dryRun);
  expect(await screen.findByText(/Updates tested and discarded/)).toBeInTheDocument();
  expect(mocks.catalog).toHaveBeenCalledWith(expect.objectContaining({
    commit: false, updates: { directory: "C:\\Updates", packages: [{ file: "kb.msu", sha256: "a".repeat(64) }] },
  }));
});

it("explains why each disabled action is unavailable", async () => {
  render(<WindowsServicingModal isOpen/>);
  expect(screen.getByRole("button",{name:"Dry Run"})).toHaveAccessibleDescription(/Enter the Windows host and SSH username/);
  await fillForm();
  fireEvent.click(screen.getByRole("button",{name:"Existing worker folder"}));
  fireEvent.change(screen.getByLabelText("Existing driver package root on worker"),{target:{value:"D:\\Drivers"}});
  expect(screen.getByRole("button",{name:"Dry Run"})).toBeEnabled();
  const commit = screen.getByRole("button",{name:"Prepare and Commit"});
  expect(commit).toBeDisabled();
  expect(commit).toHaveAccessibleDescription(/needs imported packages for managed images/);
});

it("brings a new preparation result into view", async () => {
  const scrollIntoView = vi.fn();
  window.HTMLElement.prototype.scrollIntoView = scrollIntoView;
  try {
    render(<WindowsServicingModal isOpen/>);
    await fillForm();
    fireEvent.click(screen.getByRole("button",{name:"Dry Run"}));
    const heading = await screen.findByRole("heading",{name:"Committed result"});
    // The scroll runs in a passive effect, which can flush after the heading
    // is already in the DOM.
    await waitFor(() => expect(scrollIntoView).toHaveBeenCalled());
    expect(scrollIntoView.mock.contexts.at(-1)).toContainElement(heading);
  } finally {
    delete window.HTMLElement.prototype.scrollIntoView;
  }
});
