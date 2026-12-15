import { useAuth } from "@/contexts/auth";
import { checkAdminExists } from "@/api/modules/auth";
import { findAdminOnlyPage } from "@/constants/navigation";
import { useToastStore } from "@/store/useToastStore";
import { useEffect, useRef } from "react";
import { useLocation, useNavigate } from "react-router-dom";

const ProtectedRoute = ({ children }) => {
  const { user, token, loading } = useAuth();
  const navigate = useNavigate();
  const location = useLocation();
  const warning = useToastStore((state) => state.warning);
  const adminOnlyPage = findAdminOnlyPage(location.pathname);
  const isAdminOnlyPath = adminOnlyPage !== null;
  // React may run the effect twice for one navigation (StrictMode); report
  // each denied location once.
  const reportedDenial = useRef(null);

  useEffect(() => {
    if (loading) return;
    if (user && token && user.role !== "admin" && isAdminOnlyPath) {
      if (reportedDenial.current !== location.key) {
        reportedDenial.current = location.key;
        warning(
          "Access restricted",
          `Administrator access required for ${adminOnlyPage.label}.`,
        );
      }
      navigate("/", { replace: true });
      return;
    }
    if (user && token) {
      return;
    }

    let cancelled = false;
    const redirectToAppropriateAuthPage = async () => {
      let adminExists;
      try {
        const response = await checkAdminExists();
        adminExists = !!(response.exists || response.admin_exists);
      } catch {
        // API unreachable: keep the secure default of offering login.
        adminExists = true;
      }

      if (!cancelled) {
        navigate(adminExists ? "/login" : "/initial-setup", {
          replace: true,
        });
      }
    };

    redirectToAppropriateAuthPage();
    return () => {
      cancelled = true;
    };
  }, [user, token, loading, navigate, isAdminOnlyPath, adminOnlyPage, location.key, warning]);

  if (!loading && user && token) {
    if (user.role !== "admin" && isAdminOnlyPath) return null;
    return children;
  }

  return null;
};

export default ProtectedRoute;
