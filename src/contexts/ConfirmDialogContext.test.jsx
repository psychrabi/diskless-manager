import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { ConfirmDialogProvider } from "./ConfirmDialogContext";
import { useConfirm } from "./confirmDialog";

const Trigger = ({ onResult }) => {
  const confirm = useConfirm();

  return (
    <button
      type="button"
      onClick={async () => {
        const answer = await confirm({
          title: "Delete disk",
          description: "This cannot be undone.",
          confirmText: "Delete disk",
          confirmVariant: "destructive",
          showInput: true,
          inputLabel: "Dataset name",
          requireTyping: true,
          typingValue: "tank/win11",
        });
        onResult(answer);
      }}
    >
      Delete
    </button>
  );
};

/**
 * A destructive confirmation asks the operator to retype the object name.
 * The gate has to hold: a wrong or partial value must not resolve the
 * promise that the caller awaits before deleting anything.
 */
it("blocks confirmation until the exact value is typed", async () => {
  const user = userEvent.setup();
  const onResult = vi.fn();
  render(
    <ConfirmDialogProvider>
      <Trigger onResult={onResult} />
    </ConfirmDialogProvider>,
  );

  await user.click(screen.getByRole("button", { name: "Delete" }));

  const confirmButton = await screen.findByRole("button", { name: "Delete disk" });
  expect(confirmButton).toBeDisabled();

  const input = screen.getByLabelText("Dataset name");
  await user.click(screen.getByRole("button", { name: "Copy confirmation value" }));
  expect(await navigator.clipboard.readText()).toBe("tank/win11");
  expect(input).toHaveValue("");
  expect(confirmButton).toBeDisabled();
  expect(onResult).not.toHaveBeenCalled();

  await user.type(input, "tank/win");
  expect(confirmButton).toBeDisabled();

  await user.type(input, "11");
  await waitFor(() => expect(confirmButton).toBeEnabled());

  await user.click(confirmButton);
  await waitFor(() => expect(onResult).toHaveBeenCalledWith("tank/win11"));
});

it("resolves false when the operator cancels", async () => {
  const onResult = vi.fn();
  render(
    <ConfirmDialogProvider>
      <Trigger onResult={onResult} />
    </ConfirmDialogProvider>,
  );

  await userEvent.click(screen.getByRole("button", { name: "Delete" }));
  await userEvent.click(await screen.findByRole("button", { name: "Cancel" }));

  await waitFor(() => expect(onResult).toHaveBeenCalledWith(false));
});

it("copies the selected value when the Clipboard API is unavailable", async () => {
  const user = userEvent.setup();
  const clipboard = vi.spyOn(navigator, "clipboard", "get").mockReturnValue(undefined);
  const execCommand = vi.fn(() => window.getSelection().toString() === "tank/win11");
  const original = Object.getOwnPropertyDescriptor(document, "execCommand");
  Object.defineProperty(document, "execCommand", { configurable: true, value: execCommand });
  try {
    render(
      <ConfirmDialogProvider>
        <Trigger onResult={vi.fn()} />
      </ConfirmDialogProvider>,
    );
    await user.click(screen.getByRole("button", { name: "Delete" }));
    await user.click(screen.getByRole("button", { name: "Copy confirmation value" }));
    expect(execCommand).toHaveBeenCalledWith("copy");
    expect(execCommand).toHaveReturnedWith(true);
    expect(screen.getByRole("button", { name: "Delete disk" })).toBeDisabled();
  } finally {
    clipboard.mockRestore();
    if (original) Object.defineProperty(document, "execCommand", original);
    else delete document.execCommand;
  }
});

function CheckboxTrigger({ onChange }) {
  const confirm = useConfirm();
  return (
    <button onClick={() => confirm({ checkboxLabel: "Also the group", onCheckboxChange: onChange })}>
      Ask
    </button>
  );
}

it("reports the optional checkbox and clears it for the next question", async () => {
  const onChange = vi.fn();
  render(
    <ConfirmDialogProvider>
      <CheckboxTrigger onChange={onChange} />
    </ConfirmDialogProvider>,
  );

  await userEvent.click(screen.getByRole("button", { name: "Ask" }));
  await userEvent.click(await screen.findByRole("checkbox", { name: "Also the group" }));
  expect(onChange).toHaveBeenLastCalledWith(true);

  await userEvent.click(screen.getByRole("button", { name: "Cancel" }));
  await userEvent.click(screen.getByRole("button", { name: "Ask" }));
  expect(await screen.findByRole("checkbox", { name: "Also the group" })).not.toBeChecked();
});
