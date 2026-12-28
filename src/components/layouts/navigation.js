import { Boxes, Disc3, File, FilesIcon, HardDrive, KeyRound, Laptop2, LayoutDashboard, MonitorPlay, Network, RotateCw, Server, Settings, SlidersHorizontal, SquareLibrary, Terminal, Users2 } from "lucide-react";

export const navSections = [
  {
    label: "Overview",
    items: [
      { id: "dashboard", to: "/", label: "Dashboard", icon: LayoutDashboard },
    ],
  },
  {
    label: "Client Management",
    items: [
      { id: "clients", to: "/clients", label: "Clients", icon: Laptop2 },
      { id: "groups", to: "/groups", label: "Groups", icon: Boxes },
      { id: "remote", to: "/remote", label: "Remote", icon: MonitorPlay, adminOnly: true },
    ],
  },
  {
    label: "Images and Storage",
    items: [
      { id: "images", to: "/images", label: "Images", icon: FilesIcon },
      { id: "client-provisioning", to: "/client-provisioning", label: "Image factory", icon: Disc3, adminOnly: true },
      { id: "network-drivers", to: "/network-drivers", label: "Network Drivers", icon: Network, adminOnly: true },
      { id: "installer-media", to: "/installer-media", label: "Installer Media", icon: Disc3, adminOnly: true },
      { id: "disks", to: "/disks", label: "Disks", icon: HardDrive },
      { id: "pending-recovery", to: "/pending-recovery", label: "Pending Recovery", icon: RotateCw },
    ],
  },
  {
    label: "System Operations",
    items: [
      { id: "services", to: "/services", label: "Services", icon: Server },
      { id: "logs", to: "/logs", label: "Logs", icon: File },
      {
        id: "ssh-tester",
        to: "/ssh-tester",
        label: "SSH Tester",
        icon: Terminal,
      },
    ],
  },
  {
    label: "Administration",
    items: [
      {
        id: "settings",
        to: "/settings",
        label: "System Settings",
        icon: Settings,
      },
      {
        id: "application-settings",
        to: "/application-settings",
        label: "Application Settings",
        icon: SlidersHorizontal,
      },
      { id: "setup", to: "/setup", label: "Setup Wizard", icon: SquareLibrary },
      { id: "users", to: "/users", label: "Users", icon: Users2, adminOnly: true },
      { id: "license", to: "/license", label: "License", icon: KeyRound, adminOnly: true },
    ],
  },
];


export function getNavigationItem(pathname) {
  for (const section of navSections) {
    const item = section.items.find((item) => item.to === pathname);
    if (item) return { ...item, section: section.label };
  }
  return { label: "Diskless Manager", section: "Overview" };
}
