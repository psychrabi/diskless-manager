import { SidebarInset, SidebarProvider } from "@/components/ui/sidebar";
import ErrorBoundary from "@/components/ErrorBoundary";
import { Error } from "@/components/ui/Error";
import { Loading } from "@/components/ui/Loading";
import { ToastContainer } from "@/components/ui/ToastContainer";
import { useAppStore } from "@/store/useAppStore";
import { useShallow } from "zustand/react/shallow";
import { useEffect, useRef } from "react";
import {
  Outlet,
  useLocation,
  useNavigate,
  useNavigation,
} from "react-router-dom";

import Sidebar from "@/components/layouts/Sidebar";
import Header from "@/components/layouts/Header";

const AdminLayout = () => {
  // Select only what the layout renders: a bare useAppStore() would re-render
  // this Outlet-owning layout on every store update (metrics, polling, ...).
  const {
    error,
    fetchData,
    loading,
    startClientStatusPolling,
    stopClientStatusPolling,
  } = useAppStore(
    useShallow((state) => ({
      error: state.error,
      fetchData: state.fetchData,
      loading: state.loading,
      startClientStatusPolling: state.startClientStatusPolling,
      stopClientStatusPolling: state.stopClientStatusPolling,
    }))
  );
  const navigation = useNavigation();
  const isNavigating = Boolean(navigation.location);
  const location = useLocation();
  const navigate = useNavigate();

  useEffect(() => {
    fetchData();
  }, [fetchData]);

  useEffect(() => {
    startClientStatusPolling();
    return stopClientStatusPolling;
  }, [startClientStatusPolling, stopClientStatusPolling]);

  // Restore path on mount if we are at root and have a saved path
  const pathRestored = useRef(false);
  useEffect(() => {
    if (pathRestored.current) return;
    pathRestored.current = true;
    const lastPath = localStorage.getItem("last_path");
    if (lastPath && lastPath !== "/" && location.pathname === "/") {
      navigate(lastPath, { replace: true });
    }
  }, [location.pathname, navigate]);

  // Save current path after the initial restoration.
  const isFirstRun = useRef(true);
  useEffect(() => {
    if (isFirstRun.current) {
      isFirstRun.current = false;
      return;
    }
    if (location.pathname && location.pathname !== "/login" && location.pathname !== "/setup") {
      localStorage.setItem("last_path", location.pathname);
    }
  }, [location]);

  return (
    <SidebarProvider className="h-svh min-h-0 overflow-hidden bg-background">
      <a
        href="#main-content"
        onClick={(event) => {
          event.preventDefault();
          document.getElementById("main-content")?.focus();
        }}
        className="sr-only focus:not-sr-only focus:fixed focus:top-4 focus:left-4 focus:z-50 focus:rounded-lg focus:bg-primary focus:px-4 focus:py-2 focus:text-primary-foreground"
      >
        Skip to main content
      </a>
      <Sidebar />
      <SidebarInset className="min-w-0 overflow-hidden bg-background">
        <Header />
        <div id="main-content" tabIndex={-1} className="min-h-0 flex-1 overflow-y-auto bg-background outline-none">
          <div className="relative mx-auto w-full max-w-[1640px] px-4 py-5 sm:px-7 sm:py-7 lg:px-10">
            {loading && (
              <div className="absolute inset-0 z-40 flex items-center justify-center bg-background/70">
                <Loading fullScreen={false} message="Refreshing data…" size="sm" className="min-h-0 py-0" />
              </div>
            )}
            {error && <Error error={error} />}
            {isNavigating ? (
              <Loading fullScreen={false} message="Loading page…" />
            ) : (
              <ErrorBoundary fullPage={false} resetKeys={[location.pathname]} onHome={() => navigate("/")}>
                <div key={location.pathname} className="ui-enter">
                  <Outlet />
                </div>
              </ErrorBoundary>
            )}
          </div>
        </div>
      </SidebarInset>
      <ToastContainer />
    </SidebarProvider>
  );
};

export default AdminLayout;
