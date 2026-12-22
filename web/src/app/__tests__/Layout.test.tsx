import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import Layout from "../Layout";
import { TestRouter } from "@/shared/test/test-utils";

const authMocks = vi.hoisted(() => ({
  useAuth: vi.fn(),
  useAuthMethods: vi.fn(),
}));

vi.mock("@/features/auth/auth", () => ({
  useAuth: authMocks.useAuth,
  useAuthMethods: authMocks.useAuthMethods,
}));

vi.mock("@/shared/ui/confirm", () => ({
  useConfirm: () => vi.fn().mockResolvedValue(true),
}));

vi.mock("@/shared/api/base", () => ({
  request: vi.fn().mockResolvedValue({
    runtime: { epoch: "layout-test", admission: "open" },
    build: { commit: "layout-test" },
  }),
}));
vi.mock("../apiHealth", () => ({
  useApiHealth: () => null,
}));

vi.mock("@/shared/hooks/useDocumentVisible", () => ({
  useDocumentVisible: () => false,
}));

function renderLayout() {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
      },
    },
  });

  return render(
    <QueryClientProvider client={queryClient}>
      <TestRouter initialEntries={["/timeline"]}>
        <Layout>
          <main>Timeline content</main>
        </Layout>
      </TestRouter>
    </QueryClientProvider>,
  );
}

describe("Layout mobile navigation", () => {
  it("opens billing from the mobile menu on hosted workspaces", async () => {
    authMocks.useAuth.mockReturnValue({
      user: { email: "owner@example.com", display_name: "Owner", role: "ADMIN" },
      logout: vi.fn(),
    });
    authMocks.useAuthMethods.mockReturnValue({ data: { sso_url: "https://longhouse.ai/" } });
    const user = userEvent.setup();
    renderLayout();
    await user.click(screen.getByRole("button", { name: "Open menu" }));
    const menu = within(screen.getByLabelText("Mobile navigation"));
    expect(menu.getByRole("link", { name: "Plan and billing" })).toHaveAttribute(
      "href", "https://longhouse.ai/dashboard?manage=1",
    );
  });

  it("treats the mobile nav as a modal sheet with a dismissible scrim", async () => {
    authMocks.useAuth.mockReturnValue({
      user: {
        email: "demo@example.com",
        display_name: "Demo User",
        role: "ADMIN",
      },
      logout: vi.fn(),
    });
    authMocks.useAuthMethods.mockReturnValue({
      data: {
        sso_url: null,
        sso_login_url: null,
      },
    });

    const user = userEvent.setup();
    const { container } = renderLayout();

    const drawer = screen.getByLabelText("Mobile navigation");
    const toggle = screen.getByRole("button", { name: "Open menu" });
    const scrim = container.querySelector(".mobile-nav-scrim");

    expect(drawer).toHaveAttribute("aria-hidden", "true");
    expect(drawer).not.toHaveClass("open");
    expect(scrim).not.toHaveClass("visible");

    await user.click(toggle);

    expect(drawer).toHaveAttribute("aria-hidden", "false");
    expect(drawer).toHaveClass("open");
    expect(within(drawer).queryByRole("link", { name: "Plan and billing" })).not.toBeInTheDocument();
    expect(scrim).toHaveClass("visible");

    if (!scrim) {
      throw new Error("Expected mobile nav scrim to render");
    }

    await user.click(scrim);

    expect(drawer).toHaveAttribute("aria-hidden", "true");
    expect(drawer).not.toHaveClass("open");
    expect(scrim).not.toHaveClass("visible");
  });
});

describe("Layout user menu logout", () => {
  function openMenu(ssoUrl: string | null) {
    const logout = vi.fn().mockResolvedValue(true);
    authMocks.useAuth.mockReturnValue({
      user: { email: "owner@example.com", display_name: "Owner", role: "ADMIN" },
      logout,
    });
    authMocks.useAuthMethods.mockReturnValue({
      data: { sso_url: ssoUrl, sso_login_url: ssoUrl ? `${ssoUrl}/auth/start` : null },
    });
    renderLayout();
    screen.getByTitle("Account menu").click();
    return logout;
  }

  it("offers Log out and Log out everywhere on hosted tenants", () => {
    openMenu("https://control.longhouse.ai");
    // The closed mobile drawer is hidden, so each action is found once.
    expect(screen.getByRole("button", { name: /^Log out$/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Log out everywhere" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Switch account" })).not.toBeInTheDocument();
    // Plan and billing live on the control plane's dashboard, which would
    // otherwise send an account with a running Longhouse straight back here.
    expect(screen.getByRole("link", { name: "Plan and billing" })).toHaveAttribute(
      "href",
      "https://control.longhouse.ai/dashboard?manage=1",
    );
  });

  it("offers the same two on self-host tenants, without the control plane", () => {
    openMenu(null);
    expect(screen.getByRole("button", { name: /^Log out$/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Log out everywhere" })).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Plan and billing" })).not.toBeInTheDocument();
  });

  it("logs out this browser only, then signs out of the control plane here", async () => {
    const assign = vi.fn();
    vi.stubGlobal("location", { ...window.location, assign, replace: vi.fn(), href: "https://me.longhouse.ai/timeline" });
    const logout = openMenu("https://control.longhouse.ai");
    await userEvent.click(screen.getByRole("button", { name: /^Log out$/ }));
    expect(logout).toHaveBeenCalledWith();
    expect(assign).toHaveBeenCalledWith(expect.stringContaining("https://control.longhouse.ai/auth/logout?return_to="));
    vi.unstubAllGlobals();
  });

  it("logs out everywhere on the server and needs no control-plane page", async () => {
    const assign = vi.fn();
    const replace = vi.fn();
    vi.stubGlobal("location", { ...window.location, assign, replace, href: "https://me.longhouse.ai/timeline" });
    const logout = openMenu("https://control.longhouse.ai");
    await userEvent.click(screen.getByRole("button", { name: "Log out everywhere" }));
    expect(logout).toHaveBeenCalledWith(true);
    expect(assign).not.toHaveBeenCalled();
    expect(replace).toHaveBeenCalled();
    vi.unstubAllGlobals();
  });
});
