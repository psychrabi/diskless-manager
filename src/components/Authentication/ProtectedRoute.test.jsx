import { render, screen } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { beforeEach, describe, expect, it } from "vitest";
import { AuthContext } from "@/contexts/auth";
import { useToastStore } from "@/store/useToastStore";
import ProtectedRoute from "./ProtectedRoute";

function renderPath(role, initialPath = "/installer-media") {
  return render(
    <AuthContext.Provider value={{ loading: false, user: { role }, token: "token" }}>
      <MemoryRouter initialEntries={[initialPath]}>
        <Routes>
          <Route path="/" element={<p>Home</p>} />
          <Route path="/installer-media" element={<ProtectedRoute><p>Installer Media page</p></ProtectedRoute>} />
          <Route path="/network-drivers" element={<ProtectedRoute><p>Network Drivers page</p></ProtectedRoute>} />
        </Routes>
      </MemoryRouter>
    </AuthContext.Provider>,
  );
}

const toastDescriptions = () => useToastStore.getState().toasts.map((toast) => toast.description);

beforeEach(() => useToastStore.getState().clear());

describe("installer media route access", () => {
  it("redirects non-admins away from the page", async () => {
    renderPath("user");
    expect(await screen.findByText("Home")).toBeInTheDocument();
    expect(screen.queryByText("Installer Media page")).not.toBeInTheDocument();
  });

  it("redirects non-admins when the protected page has a trailing slash", async () => {
    renderPath("user", "/installer-media/");
    expect(await screen.findByText("Home")).toBeInTheDocument();
    expect(screen.queryByText("Installer Media page")).not.toBeInTheDocument();
  });

  it("allows admins to reach the page", () => {
    renderPath("admin");
    expect(screen.getByText("Installer Media page")).toBeInTheDocument();
  });

  it("explains the redirect with a toast naming the page", async () => {
    renderPath("user");
    expect(await screen.findByText("Home")).toBeInTheDocument();
    expect(toastDescriptions()).toEqual(["Administrator access required for Installer Media."]);
  });

  it("guards every page the navigation marks as admin-only", async () => {
    renderPath("user", "/network-drivers");
    expect(await screen.findByText("Home")).toBeInTheDocument();
    expect(screen.queryByText("Network Drivers page")).not.toBeInTheDocument();
    expect(toastDescriptions()).toEqual(["Administrator access required for Network Drivers."]);
  });

  it("does not warn admins", () => {
    renderPath("admin", "/network-drivers");
    expect(screen.getByText("Network Drivers page")).toBeInTheDocument();
    expect(toastDescriptions()).toEqual([]);
  });
});
