import { expect, it } from "vitest";
import { newAccountPassword } from "./newAccountPassword";

it("enforces the server's UTF-8 byte limit and ASCII character requirements", () => {
  for (const password of ["abc123", "ébcdefg1", "Abcdefg１", "Aa1éé", "Aa12" + "é".repeat(35)]) {
    expect(newAccountPassword.safeParse(password).success, password).toBe(false);
  }
  for (const password of ["Aa1ééé", "Aa12" + "é".repeat(34)]) {
    expect(newAccountPassword.safeParse(password).success, password).toBe(true);
  }
});
