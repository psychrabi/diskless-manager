import { navSections } from "@/components/layouts/navigation";

// The sidebar's `adminOnly` flags are the single source of truth for pages a
// non-admin may not open. The route guard reads this list so the two cannot
// drift apart. This is a UI convenience only: the server enforces every
// privileged API on its own.
export const adminOnlyPages = navSections
  .flatMap((section) => section.items)
  .filter((item) => item.adminOnly)
  .map(({ to, label }) => ({ path: to, label }));

export function normalizePathname(pathname) {
  return pathname.replace(/\/+$/, "") || "/";
}

/** Returns the admin-only page matching `pathname`, or `null`. */
export function findAdminOnlyPage(pathname) {
  const path = normalizePathname(pathname);
  return adminOnlyPages.find((page) => page.path === path) ?? null;
}
