import { createContext, lazy, Suspense, useState, type ReactNode } from "react";

const Draft = lazy(() => import("./NewSessionComposer").then(m => ({ default: m.RoutedDraft })));
export const HasLaunchDraft = createContext(false);
export const DraftTarget = createContext<(node: HTMLDivElement | null) => void>(() => {});

// Keep the form and pending image compression alive in the authenticated shell.
// Only mount the visual controls while the route supplies a portal target.
export function LaunchDraft({ children }: { children: ReactNode }) {
  const [target, setTarget] = useState<HTMLDivElement | null>();
  const [dirty, setDirty] = useState(false);
  const [generation, reset] = useState(0);
  return (
    <DraftTarget.Provider value={setTarget}>
      <HasLaunchDraft.Provider value={dirty}>{children}</HasLaunchDraft.Provider>
      {target !== undefined && (
        <Suspense fallback={null}>
          <Draft
            key={generation}
            target={target}
            reportDraft={setDirty}
            reset={() => {
              setDirty(false);
              setTarget(current => current ?? undefined);
              reset(value => value + 1);
            }}
          />
        </Suspense>
      )}
    </DraftTarget.Provider>
  );
}
