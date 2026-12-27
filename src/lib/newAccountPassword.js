import { z } from "zod";

export const newAccountPassword = z.string()
  .refine((password) => {
    const bytes = new TextEncoder().encode(password).length;
    return bytes >= 8 && bytes <= 72;
  }, "Password must be 8–72 bytes")
  .regex(/[a-z]/, "Password must contain a lowercase letter")
  .regex(/[A-Z]/, "Password must contain an uppercase letter")
  .regex(/[0-9]/, "Password must contain a number");
