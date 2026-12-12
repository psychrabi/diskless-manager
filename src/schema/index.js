import { z } from "zod";

export const clientLifecycleSchema = z.object({
  non_persistent_reset_delay_minutes: z.coerce.number().int().min(1).max(1440).default(5),
  // Mirrors the server-side ClientLifecycleConfig bounds for the iPXE-to-OS
  // handoff window in which a boot is not treated as an offline client.
  boot_handoff_seconds: z.coerce.number().int().min(30).max(900).default(300),
});

export const clientFeaturesSchema = z.object({
  enable_chap_authentication: z.boolean().default(false),
  enable_experimental_nvme_target: z.boolean().default(false),
});

const httpUrl = (message) =>
  z.string().refine((value) => /^https?:\/\/\S+$/.test(value), message);

// Mirrors the server-side LiveBootEntry validation.
export const liveBootEntrySchema = z.object({
  architecture: z.enum(["any", "x86_64", "arm64"]).default("any"),
  shim: z.union([z.literal(""), httpUrl("Use an HTTP or HTTPS shim URL")]).default(""),
  label: z.string().trim().min(1, "Label is required").max(64, "Label is too long"),
  kernel: httpUrl("Kernel must be an http(s) URL"),
  initrd: z
    .string()
    .refine(
      (value) => value === "" || /^https?:\/\/\S+$/.test(value),
      "Initrd must be empty or an http(s) URL"
    ),
  cmdline: z.string().refine((value) => !value.includes("\n"), "Command line must be one line"),
}).refine((entry) => !entry.shim || entry.architecture !== "any", {
  message: "Select the architecture that matches this shim",
  path: ["shim"],
});

export const liveBootSchema = z.object({
  enabled: z.boolean().default(false),
  entries: z.array(liveBootEntrySchema).max(32, "At most 32 entries"),
});

// Mirrors the server-side SparePrewarmConfig validation bounds.
export const storagePrewarmSchema = z.object({
  spare_prewarm: z.object({
    enabled: z.boolean().default(false),
    max_ready_spares: z.coerce.number().int().min(0).max(64).default(2),
    ttl_hours: z.coerce.number().int().min(1).max(168).default(24),
    min_free_bytes: z.number().int().min(0).default(50 * 1024 ** 3),
  }),
  // Mirrors the server-side RetentionConfig bounds.
  retention: z
    .object({
      enabled: z.boolean().default(false),
      dry_run: z.boolean().default(true),
      min_keep_snapshots: z.coerce.number().int().min(0).max(100).default(3),
      min_age_hours: z.coerce.number().int().min(1).max(8760).default(168),
    })
    .default({}),
  // Mirrors the server-side MaintenanceConfig bounds.
  maintenance: z
    .object({
      enabled: z.boolean().default(false),
      scrub_interval_days: z.coerce.number().int().min(1).max(365).default(30),
      trim_interval_days: z.coerce.number().int().min(1).max(365).default(7),
      window_start_hour: z.coerce.number().int().min(0).max(23).default(2),
      window_end_hour: z.coerce.number().int().min(0).max(23).default(5),
    })
    .default({}),
});

export const windowsServicingSchema = z.object({
  worker_host: z.string().default(""),
  worker_username: z.string().default(""),
  helper_executable_path: z.string().default(""),
  iscsi_portal: z.string().default(""),
  report_server_url: z.string().default(""),
  driver_install_strategy: z.enum(["offline_dism", "nexboot_boot_time"]).default("offline_dism"),
});

// Helper for IP address validation
const ipSchema = z.ipv4();

// Helper for MAC address validation
const macSchema = z
  .string()
  .regex(/^([0-9A-Fa-f]{2}[:-]){5}([0-9A-Fa-f]{2})$/, "Invalid MAC address");

export const dhcpSchema = z.object({
  enabled: z.boolean(),
  subnet_ip: ipSchema,
  start_ip: ipSchema,
  end_ip: ipSchema,
  subnet_mask: ipSchema,
  gateway_ip: ipSchema,
  dns_server1: ipSchema,
  dns_server2: ipSchema,
  broadcast_ip: ipSchema,
  next_server_ip: ipSchema,
  boot_server_ip: ipSchema,
  boot_script: z.string(),
  boot_file_legacy: z.string(),
  boot_file_uefi32: z.string(),
  boot_file_uefi64: z.string(),
  boot_file_uefi_arm64: z.string(),
  boot_file_uefi64_shim: z.string(),
  boot_file_uefi_arm64_shim: z.string(),
});

export const tftpSchema = z.object({
  enabled: z.boolean(),
  root_dir: z.string().min(1, "TFTP Root directory is required"),
  server_ip: ipSchema,
  port: z.coerce.number().min(1, "TFTP Port is required"),
  options: z.string().min(1, "TFTP Options are required"),
});

export const httpSchema = z.object({
  enabled: z.boolean(),
  root_dir: z.string().min(1, "HTTP Root directory is required"),
  server_ip: ipSchema,
  port: z.coerce.number().min(1, "HTTP Port is required"),
});

export const iscsiSchema = z.object({
  enabled: z.boolean(),
  target_prefix: z.string().min(1, "Target prefix is required"),
  portal_port: z.coerce.number().min(1, "Portal port is required"),
  targets_dir: z.string().min(1, "Targets directory is required"),
});

export const sambaSchema = z.object({
  enabled: z.boolean(),
  guest_ok: z.boolean(),
  read_only: z.boolean(),
  share_name: z.string().min(1, "Share name is required"),
  share_path: z.string().min(1, "Share path is required"),
  workgroup: z.string().min(1, "Workgroup is required"),
});

export const serverSchema = z.object({
  interface: z.array(z.string()).min(1, "Select at least one interface"),
  ip_address: ipSchema,
  netmask: ipSchema,
  gateway: ipSchema,
  dns: z.string().refine(
    (val) =>
      val
        .split(",")
        .map((s) => s.trim())
        .every((ip) => z.ipv4().safeParse(ip).success),
    "Must be a comma-separated list of valid IPv4 addresses"
  ),
  hostname: z.string().min(1, "Hostname is required"),
  domain: z.string().min(1, "Domain is required"),
});

export const clientSchema = z.object({
  name: z.string().min(1, "Client name is required"),
  mac: macSchema,
  ip: ipSchema,
  master: z.string().min(1, "Image selection is required"),
  snapshot: z.string().optional().nullable(),
  installer_media_id: z.string().optional().nullable(),
  keep_writeback: z.boolean().default(false),
  use_game_disk: z.boolean().default(false),
  game_disks: z.array(z.string()).default([]),
  chap_enabled: z.boolean().default(true),
  enabled: z.boolean().default(true),
});

export const imageSchema = z.object({
  name: z.string().min(1, "Image name is required"),
  os_type: z.enum(["linux", "windows"]).default("windows"),
  size_gb: z.coerce.number().min(1, "Image Size is required"),
  format: z.enum(["raw", "qcow2"]).optional().default("raw"),
  description: z.string().optional(),
});
