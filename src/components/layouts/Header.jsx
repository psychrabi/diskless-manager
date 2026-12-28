import { useLocation } from "react-router-dom";
import {
  Breadcrumb, BreadcrumbItem, BreadcrumbList,
  BreadcrumbPage, BreadcrumbSeparator,
} from "@/components/ui/breadcrumb";
import { Separator } from "@/components/ui/separator";
import { SidebarTrigger } from "@/components/ui/sidebar";
import ThemeToggle from "./ThemeToggle";
import { getNavigationItem } from "./navigation";
import { useMetricsStatus } from "@/contexts/useMetrics";

export default function Header() {
  const { pathname } = useLocation();
  const current = getNavigationItem(pathname);
  const { isConnected, error } = useMetricsStatus();
  const statusLabel = isConnected ? "Telemetry live" : error ? "Telemetry offline" : "Connecting";
  const compactStatus = isConnected ? "Live" : error ? "Offline" : "Connecting";
  const statusTone = isConnected
    ? "border-success/25 text-success"
    : "border-border text-muted-foreground";

  return (
    <header className="flex h-14 shrink-0 items-center justify-between gap-3 border-b border-border bg-card px-4 sm:px-7 lg:px-10">
      <div className="flex min-w-0 items-center gap-3">
        <SidebarTrigger className="-ml-1 text-muted-foreground hover:text-foreground" aria-label="Toggle navigation" />
        <Separator orientation="vertical" className="data-vertical:h-4 data-vertical:self-auto" />
        <Breadcrumb className="min-w-0">
          <BreadcrumbList className="flex-nowrap items-center gap-2 text-[13px] sm:gap-2.5 xl:text-sm">
            <BreadcrumbItem className="hidden sm:flex">
              <span className="text-xs font-medium text-muted-foreground">{current.section}</span>
            </BreadcrumbItem>
            <BreadcrumbSeparator className="hidden text-border sm:block" />
            <BreadcrumbItem className="min-w-0">
              <BreadcrumbPage className="truncate font-medium text-foreground">{current.label}</BreadcrumbPage>
            </BreadcrumbItem>
          </BreadcrumbList>
        </Breadcrumb>
      </div>
      <div className="flex shrink-0 items-center gap-1 sm:gap-2">
        <div
          className={`flex items-center gap-1.5 rounded-full border px-1.5 py-1 sm:gap-2 sm:px-2.5 ${statusTone}`}
          role="status"
          aria-live="polite"
          title={isConnected ? "Live telemetry connected" : error ? "Telemetry disconnected" : "Connecting to telemetry"}
        >
          <span
            className={`size-1.5 rounded-full ${isConnected ? "bg-success" : "bg-muted-foreground/60"}`}
            aria-hidden="true"
          />
          <span className="hidden text-xs font-medium sm:inline">{statusLabel}</span>
          <span className="sr-only sm:hidden">{statusLabel}</span>
          <span className="text-xs font-medium sm:hidden" aria-hidden="true">{compactStatus}</span>
        </div>
        <ThemeToggle />
      </div>
    </header>
  );
}
