import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import LinuxImageBuilderModal from "./LinuxImageBuilderModal";

const mocks = vi.hoisted(() => ({
  listMedia: vi.fn(),
  preflight: vi.fn(),
  build: vi.fn(),
  operations: vi.fn(),
  success: vi.fn(),
  error: vi.fn(),
}));

vi.mock("@/api/modules/installerMedia", () => ({ listInstallerMedia: mocks.listMedia }));
vi.mock("@/api/modules/linuxImageBuilder", () => ({
  preflightLinuxImageBuild: mocks.preflight,
  buildLinuxImage: mocks.build,
  listLinuxImageOperations: mocks.operations,
}));
vi.mock("@/store/useToastStore", () => ({
  useToastStore: () => ({ success: mocks.success, error: mocks.error }),
}));

beforeEach(() => {
  vi.resetAllMocks();
  mocks.operations.mockResolvedValue([]);
  mocks.listMedia.mockResolvedValue([{
    id: "ubuntu-iso",
    display_name: "Ubuntu Desktop",
    media_type: "linux_iso",
    validation_state: "valid",
  }]);
  mocks.preflight.mockResolvedValue({ distro: "ubuntu", minimum_size_gb: 20, target_size_gb: 50 });
  mocks.build.mockResolvedValue({ name: "tank/images/lab-linux" });
});

it("builds with the selected first-boot account and sudo setting", async () => {
  const onClose = vi.fn();
  render(<LinuxImageBuilderModal isOpen onClose={onClose} />);

  fireEvent.change(await screen.findByLabelText("Image name"), { target: { value: "lab-linux" } });
  fireEvent.change(screen.getByLabelText("First-boot username"), { target: { value: "labadmin" } });
  fireEvent.change(screen.getByLabelText("First-boot password"), { target: { value: "a-private-password" } });
  const sudoOption = screen.getByRole("checkbox", { name: "Grant this account sudo access" });
  expect(sudoOption).toBeChecked();
  fireEvent.click(sudoOption);
  expect(sudoOption).not.toBeChecked();
  fireEvent.click(sudoOption);

  fireEvent.click(screen.getByRole("button", { name: "Check ISO" }));
  expect(await screen.findByText(/ISO preflight passed/)).toBeInTheDocument();
  fireEvent.click(screen.getByRole("checkbox", { name: /Create a new 50 GiB ZFS image/ }));
  fireEvent.click(screen.getByRole("button", { name: "Build Image" }));

  await waitFor(() => expect(mocks.build).toHaveBeenCalledWith({
    media_id: "ubuntu-iso",
    name: "lab-linux",
    size_gb: 50,
    username: "labadmin",
    password: "a-private-password",
    sudo_user: true,
    confirm_create: true,
    progress_id: expect.stringMatching(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/),
  }));
  await waitFor(() => expect(onClose).toHaveBeenCalledOnce());
  expect(mocks.success).toHaveBeenCalledOnce();
});

afterEach(() => vi.useRealTimers());

const operation = (values) => ({
  kind: "build",
  image_name: "lab-linux",
  state: "running",
  step: "copying_files",
  percent: 42,
  error: null,
  elapsed_seconds: 125,
  ...values,
});
const advance = (ms) => act(() => vi.advanceTimersByTimeAsync(ms));
const click = (name) => act(async () => fireEvent.click(screen.getByRole("button", { name })));

/** Return a promise's controls so a test decides when a request ends. */
function pending(mock) {
  const controls = {};
  mock.mockReturnValue(new Promise((resolve, reject) => Object.assign(controls, { resolve, reject })));
  return controls;
}

async function startBuild(props) {
  vi.useFakeTimers();
  const view = render(<LinuxImageBuilderModal isOpen {...props} />);
  await advance(0);
  fireEvent.change(screen.getByLabelText("Image name"), { target: { value: "lab-linux" } });
  fireEvent.change(screen.getByLabelText("First-boot username"), { target: { value: "labadmin" } });
  fireEvent.change(screen.getByLabelText("First-boot password"), { target: { value: "a-private-password" } });
  await click("Check ISO");
  fireEvent.click(screen.getByRole("checkbox", { name: /Create a new 50 GiB ZFS image/ }));
  await click("Build Image");
  return { ...view, id: mocks.build.mock.calls[0][0].progress_id };
}

it("matches an ISO check to its own operation when two run at once", async () => {
  vi.useFakeTimers();
  const request = pending(mocks.preflight);
  render(<LinuxImageBuilderModal isOpen />);
  await advance(0);
  await click("Check ISO");
  const bar = () => screen.getByRole("progressbar", { name: "ISO check" });
  expect(bar()).not.toHaveAttribute("aria-valuenow");

  const id = mocks.preflight.mock.calls[0][0].progress_id;
  const check = { kind: "check", image_name: null, step: "verifying_iso" };
  mocks.operations.mockResolvedValue([
    operation({ ...check, id: "someone-else", percent: 90 }),
    operation({ ...check, id, percent: 17 }),
  ]);
  await advance(1000);
  expect(bar()).toHaveAttribute("aria-valuenow", "17");
  expect(screen.getByText("Verifying the ISO file…")).toHaveAttribute("role", "status");

  await act(async () => request.resolve({ distro: "ubuntu", target_size_gb: 50 }));
  expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
  expect(screen.getByText(/ISO preflight passed/)).toBeInTheDocument();
});

it("shows the step and percentage, and no number when none is known", async () => {
  pending(mocks.build);
  const { id } = await startBuild();
  mocks.operations.mockResolvedValue([operation({ id })]);
  await advance(1000);
  const bar = screen.getByRole("progressbar", { name: "Build of lab-linux" });
  expect(bar).toHaveAttribute("aria-valuenow", "42");
  expect(screen.getByRole("status")).toHaveTextContent(/^Copying system files…$/);
  expect(screen.getByText("42%")).toBeInTheDocument();
  expect(screen.getByText("Elapsed 2:05")).toBeInTheDocument();

  mocks.operations.mockResolvedValue([operation({ id, step: "installing_packages", percent: null })]);
  await advance(1000);
  expect(bar).not.toHaveAttribute("aria-valuenow");
  expect(screen.getByRole("status")).toHaveTextContent("Installing boot packages");
  expect(screen.queryByText(/%/)).not.toBeInTheDocument();
});

it("keeps building after the dialog is closed and shows the build when reopened", async () => {
  const request = pending(mocks.build);
  const onClose = vi.fn();
  const onChanged = vi.fn();
  const { id, rerender } = await startBuild({ onClose, onChanged });
  mocks.operations.mockResolvedValue([operation({ id })]);
  await advance(1000);
  await click("Keep building in the background");
  expect(onClose).toHaveBeenCalledOnce();

  rerender(<LinuxImageBuilderModal isOpen={false} onClose={onClose} onChanged={onChanged} />);
  await advance(1000);
  rerender(<LinuxImageBuilderModal isOpen onClose={onClose} onChanged={onChanged} />);
  await advance(0);
  expect(screen.getByRole("progressbar", { name: "Build of lab-linux" })).toHaveAttribute("aria-valuenow", "42");

  mocks.operations.mockResolvedValue([operation({ id, state: "completed", step: "publishing_image", percent: null })]);
  await advance(1000);
  await act(async () => request.resolve({ name: "tank/images/lab-linux" }));
  expect(screen.getByText("Finished successfully")).toBeInTheDocument();
  expect(mocks.success).toHaveBeenCalledOnce();
  expect(onChanged).toHaveBeenCalledOnce();
  expect(onClose).toHaveBeenCalledOnce();
});

it("finds a running build after a page reload and shows how it failed", async () => {
  vi.useFakeTimers();
  const onChanged = vi.fn();
  mocks.operations.mockResolvedValue([operation({ id: "reloaded" })]);
  render(<LinuxImageBuilderModal isOpen onChanged={onChanged} />);
  await advance(0);
  expect(screen.getByRole("progressbar", { name: "Build of lab-linux" })).toBeInTheDocument();

  mocks.operations.mockResolvedValue([operation({ id: "reloaded", state: "failed", error: "Linux image build failed" })]);
  await advance(1000);
  expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
  expect(screen.getByText("Failed while: Copying system files")).toBeInTheDocument();
  expect(screen.getByRole("alert")).toHaveTextContent("Linux image build failed");
  expect(mocks.error).toHaveBeenCalledOnce();
  expect(onChanged).toHaveBeenCalledOnce();

  const calls = mocks.operations.mock.calls.length;
  await advance(5000);
  expect(mocks.operations).toHaveBeenCalledTimes(calls);
});

it("keeps following a build whose request was cut off", async () => {
  const request = pending(mocks.build);
  const { id } = await startBuild();
  mocks.operations.mockResolvedValue([operation({ id })]);
  await act(async () => request.reject(new Error("Failed to fetch")));
  expect(mocks.error).not.toHaveBeenCalled();
  expect(screen.getByRole("progressbar", { name: "Build of lab-linux" })).toBeInTheDocument();

  mocks.operations.mockRejectedValueOnce(new Error("offline"));
  await advance(1000);
  expect(screen.getByText(/Progress could not be updated/)).toBeInTheDocument();
  // The server restarted and no longer knows the build.
  mocks.operations.mockResolvedValue([]);
  await advance(1000);
  expect(screen.getByRole("alert")).toHaveTextContent("The server no longer reports this build");
  expect(screen.getByRole("button", { name: "Build Image" })).toBeInTheDocument();
});

it("keeps following a build when the server cannot be reached at all", async () => {
  const request = pending(mocks.build);
  const { id } = await startBuild();
  mocks.operations.mockRejectedValue(new Error("offline"));
  await act(async () => request.reject(new Error("Failed to fetch")));
  expect(mocks.error).not.toHaveBeenCalled();

  mocks.operations.mockResolvedValue([operation({ id, state: "completed" })]);
  await advance(1000);
  await advance(1000);
  expect(mocks.success).toHaveBeenCalledOnce();
});

it("shows a refused build in the form", async () => {
  mocks.build.mockRejectedValue(new Error("Confirm creation first"));
  await startBuild();
  expect(screen.getByRole("alert")).toHaveTextContent("Confirm creation first");
  expect(mocks.error).toHaveBeenCalledOnce();
  expect(screen.getByLabelText("Image name")).toHaveValue("lab-linux");
});
