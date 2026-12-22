import SetupGate from "@/components/Authentication/SetupGate";
import UserManagement from "@/components/UserManagement";
import PublicRoute from "@/components/Authentication/PublicRoute";
import PublicLayout from "@/components/layouts/PublicLayout";
import RouteErrorBoundary from "@/components/RouteErrorBoundary";
import { createBrowserRouter } from "react-router-dom";

import {
  Adminlayout,
  ClientManagement,
  RemoteView,
  PendingRecovery,
  ImageManagement,
  NetworkDrivers,
  InstallerMedia,
  ClientProvisioning,
  Dashboard,
  Setup,
  SettingManagement,
  ServiceManagement,
  DisksManagement,
  GroupManagement,
  LicenseManagement,
  ApplicationSettings,
  Logs,
  SshTester,
  Login,
  InitialSetup,
  ProtectedRoute,
} from "./pages";

export const router = createBrowserRouter([
  {
    path: "/",
    element: <PublicLayout />,
    errorElement: <RouteErrorBoundary />,
    children: [
      {
        path: "/login",
        element: (
          <PublicRoute>
            <Login />
          </PublicRoute>
        ),
      },
      {
        path: "/initial-setup",
        element: (
          <PublicRoute>
            <InitialSetup />
          </PublicRoute>
        ),
      },
      {
        path: "/setup",
        element: <ProtectedRoute><SetupGate setup><Setup /></SetupGate></ProtectedRoute>,
      },
    ].map((route) => ({ ...route, errorElement: <RouteErrorBoundary fullPage={false} /> })),
  },
  {
    path: "/",
    errorElement: <RouteErrorBoundary />,
    element: (
      <ProtectedRoute>
        <SetupGate><Adminlayout /></SetupGate>
      </ProtectedRoute>
    ),
    children: [
      {
        index: true,
        element: <Dashboard />,
      },
      {
        path: "/clients",
        element: <ClientManagement />,
      },
      {
        path: "/remote",
        element: <RemoteView />,
      },
      {
        path: "/pending-recovery",
        element: <PendingRecovery />,
      },
      {
        path: "/groups",
        element: <GroupManagement />,
      },
      {
        path: "/disks",
        element: <DisksManagement />,
      },
      {
        path: "/images",
        element: <ImageManagement />,
      },
      {
        path: "/network-drivers",
        element: <NetworkDrivers />,
      },
      {
        path: "/installer-media",
        element: <InstallerMedia />,
      },
      {
        path: "/client-provisioning",
        element: <ClientProvisioning />,
      },
      {
        path: "/services",
        element: <ServiceManagement />,
      },
      {
        path: "/settings",
        element: <SettingManagement />,
      },
      {
        path: "/license",
        element: <LicenseManagement />,
      },
      {
        path: "/application-settings",
        element: <ApplicationSettings />,
      },
            {
        path: "/users",
        element: <UserManagement />,
      },
      {
        path: "/logs",
        element: <Logs />,
      },
      {
        path: "/ssh-tester",
        element: <SshTester />,
      },
    ].map((route) => ({ ...route, errorElement: <RouteErrorBoundary fullPage={false} /> })),
  },
  {
    path: "*",
    loader: () => { throw new Response(null, { status: 404 }); },
    errorElement: <RouteErrorBoundary />,
  },
]);
