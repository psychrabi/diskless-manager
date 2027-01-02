import { expect, it } from "vitest";
import { checkClientResponse, runClientBatch } from "./clientBatch";

it("caps concurrency, preserves order and continues past both kinds of failure", async () => {
  let active = 0;
  let peak = 0;
  const results = await runClientBatch([0, 1, 2, 3, 4, 5, 6], 4, async (index) => {
    peak = Math.max(peak, ++active);
    await new Promise((resolve) => setTimeout(resolve, index === 0 ? 10 : 0));
    active--;
    if (index === 2) throw new Error("Offline");
    return checkClientResponse(index === 1 ? { success: false, message: "Rejected" } : { note: String(index) }).note;
  });
  expect(peak).toBe(4);
  expect(results).toEqual([
    { status: "Succeeded", message: "0" },
    { status: "Failed", message: "Rejected" },
    { status: "Failed", message: "Offline" },
    ...[3, 4, 5, 6].map((index) => ({ status: "Succeeded", message: String(index) })),
  ]);
});
