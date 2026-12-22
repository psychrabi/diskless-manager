import { lazy } from "react";

export const Adminlayout = lazy(() => import("@/components/layouts/AdminLayout"));
export const ClientManagement = lazy(() => import("@/components/ClientManagement"));
export const GroupManagement = lazy(() => import("@/components/GroupManagement"));
export const RemoteView = lazy(() => import("@/components/RemoteView"));
export const PendingRecovery = lazy(() => import("@/components/PendingRecovery"));
export const ImageManagement = lazy(() => import("@/components/ImageManagement"));
export const NetworkDrivers = lazy(() => import("@/components/NetworkDrivers"));
export const InstallerMedia = lazy(() => import("@/components/InstallerMedia"));
export const ClientProvisioning = lazy(() => import("@/components/ClientProvisioning"));
export const Dashboard = lazy(() => import("@/components/Dashboard"));
export const Setup = lazy(() => import("@/components/Setup"));
export const SettingManagement = lazy(() => import("@/components/SettingsManagement"));
export const ServiceManagement = lazy(() => import("@/components/ServiceManagement"));
export const DisksManagement = lazy(() => import("@/components/DisksManagement"));
export const LicenseManagement = lazy(() => import("@/components/LicenseManagement"));
export const ApplicationSettings = lazy(() =>
  import("@/components/ApplicationManagement")
);
export const Logs = lazy(() => import("@/components/Logs"));
export const SshTester = lazy(() => import("@/components/SshTester/SshTester"));
export const Login = lazy(() => import("@/components/Authentication/Login"));
export const InitialSetup = lazy(() =>
  import("@/components/Authentication/InitialSetup")
);
export const ProtectedRoute = lazy(() =>
  import("@/components/Authentication/ProtectedRoute")
);

