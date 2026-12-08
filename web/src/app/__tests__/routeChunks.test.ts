import { createElement, Suspense } from "react";
import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

const loaded = vi.hoisted(() => [] as string[]);
vi.mock("@/features/session/SessionDetailPage", () => {
  loaded.push("SessionDetailPage");
  return { default: () => "session page" };
});
vi.mock("@/features/session/rail/SessionRailLayout", () => {
  loaded.push("SessionRailLayout");
  return { default: () => "rail layout" };
});

import { preloadSessionDetailPage, sessionDetailRoute, sessionRailLayoutRoute } from "../routeChunks";

describe("preloadSessionDetailPage", () => {
  it("loads every lazy chunk the session route renders, then renders it without a fallback", async () => {
    preloadSessionDetailPage();
    await vi.waitFor(() => expect([...loaded].sort()).toEqual(["SessionDetailPage", "SessionRailLayout"]));
    await Promise.all([sessionDetailRoute.load(), sessionRailLayoutRoute.load()]);

    // A fresh boundary whose child chunk is in hand must not commit its
    // fallback: React would then hold the page back for its reveal throttle.
    render(
      createElement(
        Suspense,
        { fallback: "loading" },
        createElement(sessionRailLayoutRoute.Component),
        createElement(sessionDetailRoute.Component),
      ),
    );
    expect(screen.queryByText("loading")).not.toBeInTheDocument();
    expect(screen.getByText(/rail layout/)).toBeInTheDocument();
    expect(screen.getByText(/session page/)).toBeInTheDocument();
  });
});
