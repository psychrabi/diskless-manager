import { z } from "zod";

const localPath = z.string().regex(/^[a-z]:[\\/][^:]*$/i, "Use a local drive path on the Windows worker.")
  .refine((path) => !path.split(/[\\/]/).includes(".."), "Use an absolute path without parent segments.");

export const windowsUpdates = z.object({
  image: localPath.refine((path) => /\.wim$/i.test(path), "Select a WIM file for offline updates."),
  directory: localPath,
  packages: z.array(z.object({
    file: z.string().regex(/^[a-z0-9._-]+\.(cab|msu)$/i, "Enter a CAB or MSU filename without a folder."),
    sha256: z.string().regex(/^[a-f0-9]{64}$/i, "Enter the trusted 64-character SHA-256 digest."),
  })).min(1).max(32).refine((items) =>
    new Set(items.map((item) => item.file.toLowerCase())).size === items.length,
  "Each package can only appear once."),
});
