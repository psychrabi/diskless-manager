import { fireEvent, render, screen } from "@testing-library/react";
import { useForm } from "react-hook-form";
import { expect, it } from "vitest";
import LiveBootForm from "./LiveBootForm";
import { liveBootEntrySchema } from "@/schema";
import catalog from "@/schema/liveCatalog.json";

function Catalog() {
  const { control, register } = useForm({ defaultValues: { entries: [] } });
  return <LiveBootForm control={control} register={register} errors={{}} />;
}

it("adds an architecture-matched cached pair without losing the distribution command line", () => {
  for (const entry of catalog) expect(liveBootEntrySchema.safeParse(entry).success).toBe(true);
  render(<Catalog />);
  fireEvent.change(screen.getByLabelText("Distribution"), { target: { value: "alpine-arm64" } });
  fireEvent.change(screen.getByLabelText(/Local cache URL/), { target: { value: "http://mirror/live-cache/" } });
  fireEvent.click(screen.getByText("Add distribution"));
  expect(screen.getByLabelText("Architecture")).toHaveValue("arm64");
  expect(screen.getByDisplayValue("http://mirror/live-cache/alpine-arm64/kernel")).toBeInTheDocument();
  expect(screen.getByDisplayValue("http://mirror/live-cache/alpine-arm64/initrd")).toBeInTheDocument();
  expect(screen.getByDisplayValue(/modloop=.*aarch64/)).toBeInTheDocument();
});
