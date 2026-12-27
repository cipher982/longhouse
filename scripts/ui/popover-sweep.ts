/**
 * Popover containment sweep: open every menu on a rendered page and prove
 * each one is fully on screen.
 *
 * Screenshots only show a page at rest, so a menu that opens below the window
 * passes every capture; the composer's model menu did exactly that until a
 * user hit it (2026-10-06). This opens each disclosure and popup trigger in
 * turn and checks whatever it opens as an overlay (absolute or fixed
 * position) against four rules:
 *
 *   1. inside the viewport,
 *   2. on top: the element at its centre and inset corners is the overlay,
 *   3. not cut off by an ancestor that clips (overflow other than visible),
 *   4. not hiding its own content: an overlay that is too short for what it
 *      holds has to scroll, or the rest can never be reached.
 *
 * A full-screen overlay (a modal's backdrop wrapper) passes those trivially,
 * so its content panels are judged too, unless the wrapper scrolls. A
 * trigger that cannot be clicked is a failure ("unreachable") unless a modal
 * dialog the scene itself renders open is what covers it. A dialog the sweep
 * opened must close on Escape ("never-closed"): the session page's branch
 * dialog did not, and every trigger after it went unchecked.
 *
 * Content a trigger expands inline (a tool row's output, a notice body) is
 * not an overlay and is not judged: it scrolls with the page. That holds for
 * everything inside the in-flow region a trigger names in aria-controls, even
 * an absolutely placed part of a row in it (a thought's clock), which a
 * scrolling transcript may legitimately cut off at its edge.
 *
 * Triggers are the ones that declare a popup: <details>, aria-haspopup and
 * aria-expanded. A declared trigger inside an opened menu (a menu item that
 * opens a drawer) is followed one level down, and dialogs a scene renders
 * already open are judged on arrival.
 *
 * Used by `ui-capture --sweep`, which `make ui-sweep` runs for every fixture
 * scene at desktop, wide, short and phone sizes.
 */
import "../playwright-store-auto.mjs";
import type { Page } from "playwright";

export type PopoverFailure = {
  trigger: string;
  overlay: string;
  rule: "viewport" | "occluded" | "clipped" | "cut" | "unreachable" | "never-opened" | "never-closed";
  detail: string;
};

export type PopoverSweepReport = {
  viewport: { width: number; height: number };
  triggers: number;
  overlaysChecked: number;
  /** Each trigger and how many overlays opening it produced. */
  opened: { trigger: string; overlays: string[] }[];
  skipped: string[];
  failures: PopoverFailure[];
};

// In-page helpers, evaluated from strings so esbuild's keepNames helper is not
// injected into the page (same reason as ui-capture's --probe).
const LABEL_FN = `(el) => {
  const id = el.getAttribute("data-testid");
  if (id) return "[data-testid=" + id + "]";
  const aria = el.getAttribute("aria-label");
  const text = (aria || el.textContent || "").trim().replace(/\\s+/g, " ").slice(0, 40);
  const cls = String(el.className || "").split(" ").filter(Boolean)[0];
  return el.tagName.toLowerCase() + (cls ? "." + cls : "") + (text ? ' "' + text + '"' : "");
}`;

// checkVisibility, not a box test: Chromium hides a closed <details>' content
// with content-visibility, and that content still reports a real box.
const VISIBLE_FN = `(el) => {
  if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true, contentVisibilityAuto: true })) return false;
  const r = el.getBoundingClientRect();
  return r.width >= 1 && r.height >= 1;
}`;

const TRIGGER_SELECTOR =
  'details:not([open]) > summary, [aria-haspopup]:not([aria-haspopup="false"]):not([aria-expanded="true"]), button[aria-expanded="false"]';

const MARK_TRIGGERS = `(() => {
  const visible = ${VISIBLE_FN};
  const label = ${LABEL_FN};
  const nodes = document.querySelectorAll('${TRIGGER_SELECTOR}');
  const out = [];
  for (const el of nodes) {
    if (el.closest("[data-sweep-trigger]")) continue;
    if (el.disabled || el.getAttribute("aria-disabled") === "true") continue;
    if (!visible(el)) continue;
    // A declared popup is swept wherever it is (the click scrolls it into
    // view); an off-screen disclosure that only expands inline is not.
    const r = el.getBoundingClientRect();
    const offscreen = r.bottom <= 0 || r.top >= innerHeight || r.right <= 0 || r.left >= innerWidth;
    if (offscreen && !el.matches('[aria-haspopup]:not([aria-haspopup="false"])')) continue;
    el.setAttribute("data-sweep-trigger", String(out.length));
    out.push(label(el));
  }
  return out;
})()`;

const SNAPSHOT_VISIBLE = `(() => {
  const visible = ${VISIBLE_FN};
  for (const el of document.querySelectorAll("body *")) el.__sweepWasVisible = visible(el);
})()`;

// mode "new": overlays that appeared since SNAPSHOT_VISIBLE. mode "open":
// dialogs and menus already showing (a scene that renders one open). parent:
// mark declared triggers inside the overlays as data-sweep-child="<parent>.<n>".
// trigger: the clicked trigger's selector, whose aria-controls region, when it
// is in flow, holds inline content rather than overlays.
const CHECK_OVERLAYS = `((mode, parent, trigger) => {
  const visible = ${VISIBLE_FN};
  const label = ${LABEL_FN};
  const vw = document.documentElement.clientWidth;
  const vh = document.documentElement.clientHeight;
  const TOL = 1;
  const appeared = [];
  // Anything newly showing, inline or not: proof a declared popup opened.
  let shown = 0;
  const triggerEl = trigger ? document.querySelector(trigger) : null;
  // A declared popup is judged wherever it renders; only a plain disclosure
  // (aria-expanded, no aria-haspopup) can name an inline region.
  const disclosure = triggerEl && !triggerEl.matches('[aria-haspopup]:not([aria-haspopup="false"])');
  const controlsId = disclosure ? triggerEl.getAttribute("aria-controls") : null;
  const controlled = controlsId ? document.getElementById(controlsId) : null;
  const inlineRegion =
    controlled && !/^(absolute|fixed)$/.test(getComputedStyle(controlled).position) ? controlled : null;
  const candidates = mode === "open"
    ? document.querySelectorAll('dialog[open], [role="dialog"], [role="alertdialog"], [aria-modal="true"], [role="menu"], [role="listbox"], [data-popover-panel]')
    : document.querySelectorAll("body *");
  for (const el of candidates) {
    if (mode === "new" && el.__sweepWasVisible) continue;
    if (!visible(el)) continue;
    shown += 1;
    const pos = getComputedStyle(el).position;
    if (mode === "new" && pos !== "absolute" && pos !== "fixed") continue;
    if (inlineRegion && inlineRegion.contains(el)) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 24 || r.height < 16) continue; // dots, carets, focus rings
    if (getComputedStyle(el).pointerEvents === "none") continue; // decoration
    appeared.push(el);
  }
  // Judge only the outermost new overlay; its children move with it.
  const roots = appeared.filter((el) => !appeared.some((other) => other !== el && other.contains(el)));
  // ...except inside a full-screen wrapper, where the panels are what can be
  // off-screen. A wrapper that scrolls brings them in itself.
  const fills = (r) => r.left <= TOL && r.top <= TOL && r.right >= vw - TOL && r.bottom >= vh - TOL;
  const scrolls = (el) => /(auto|scroll)/.test(getComputedStyle(el).overflowY) && el.scrollHeight > el.clientHeight + 1;
  const judged = roots.map((el) => ({ el, scrollable: false, panel: false }));
  const walk = (node, scrollable) => {
    for (const child of node.children) {
      if (!visible(child) || getComputedStyle(child).pointerEvents === "none") continue;
      const cr = child.getBoundingClientRect();
      if (fills(cr)) walk(child, scrollable || scrolls(child));
      else if (cr.width >= 24 && cr.height >= 16) judged.push({ el: child, scrollable, panel: true });
    }
  };
  for (const root of roots) {
    if (fills(root.getBoundingClientRect())) walk(root, scrolls(root));
  }
  const failures = [];
  for (const { el, scrollable, panel } of judged) {
    const r = el.getBoundingClientRect();
    const name = label(el);
    if (!scrollable && (r.left < -TOL || r.top < -TOL || r.right > vw + TOL || r.bottom > vh + TOL)) {
      const off = [];
      if (r.top < -TOL) off.push(Math.round(-r.top) + "px above");
      if (r.bottom > vh + TOL) off.push(Math.round(r.bottom - vh) + "px below");
      if (r.left < -TOL) off.push(Math.round(-r.left) + "px left of");
      if (r.right > vw + TOL) off.push(Math.round(r.right - vw) + "px right of");
      failures.push({ overlay: name, rule: "viewport", detail: off.join(", ") + " the window" });
      continue;
    }
    let clipped = null;
    // An absolutely positioned overlay escapes the overflow of every static
    // ancestor between it and its containing block; only that block and what
    // is above it can clip it. (A transform, filter or contain makes an
    // ancestor the containing block, so such an ancestor is still judged.)
    const containingBlock = getComputedStyle(el).position === "absolute" ? el.offsetParent : null;
    for (let a = el.parentElement; a && a !== document.body && !scrollable; a = a.parentElement) {
      const c = getComputedStyle(a);
      if (
        containingBlock &&
        a !== containingBlock &&
        containingBlock.contains(a) &&
        c.transform === "none" &&
        c.filter === "none" &&
        c.contain === "none"
      ) {
        continue;
      }
      if (c.overflowX === "visible" && c.overflowY === "visible") {
        if (c.position === "fixed") break;
        continue;
      }
      if (getComputedStyle(el).position === "fixed" && c.transform === "none" && c.contain === "none") continue;
      const ar = a.getBoundingClientRect();
      if (r.left < ar.left - TOL || r.top < ar.top - TOL || r.right > ar.right + TOL || r.bottom > ar.bottom + TOL) {
        clipped = label(a);
        break;
      }
      // A fixed ancestor escapes every clip above it.
      if (c.position === "fixed") break;
    }
    if (clipped) {
      failures.push({ overlay: name, rule: "clipped", detail: "cut off by " + clipped });
      continue;
    }
    const own = getComputedStyle(el);
    if (/(hidden|clip)/.test(own.overflowY) && el.scrollHeight > el.clientHeight + 2) {
      failures.push({ overlay: name, rule: "cut", detail: "hides " + (el.scrollHeight - el.clientHeight) + "px of its own content and does not scroll" });
      continue;
    }
    // Sample inside the rounded corner, or the point lands on the page behind it.
    const radius = parseFloat(getComputedStyle(el).borderTopLeftRadius) || 0;
    const inset = Math.min(Math.max(4, radius), r.width / 2, r.height / 2);
    const points = [
      [r.left + r.width / 2, r.top + r.height / 2],
      [r.left + inset, r.top + inset],
      [r.right - inset, r.top + inset],
      [r.left + inset, r.bottom - inset],
      [r.right - inset, r.bottom - inset],
    ];
    for (const [x, y] of points) {
      const hit = document.elementFromPoint(x, y);
      // A drawer may cover its own scrim: overlays opened together may
      // overlap each other, never the page they opened over. A panel inside
      // a full-screen overlay must be on top of its own backdrop too.
      const onTop = panel ? hit && el.contains(hit) : hit && roots.some((root) => root.contains(hit));
      if (hit && !onTop) {
        failures.push({ overlay: name, rule: "occluded", detail: "covered by " + label(hit) + " at " + Math.round(x) + "," + Math.round(y) });
        break;
      }
    }
  }
  const children = [];
  if (parent !== null) {
    for (const root of roots) {
      for (const el of root.querySelectorAll('${TRIGGER_SELECTOR}')) {
        if (el.disabled || el.getAttribute("aria-disabled") === "true" || !visible(el)) continue;
        el.setAttribute("data-sweep-child", parent + "." + children.length);
        children.push(label(el));
      }
    }
  }
  return { checked: judged.length, shown, overlays: judged.map(({ el }) => label(el)), failures, children };
})`;

const CLOSE_DETAILS = `((selector) => {
  const el = document.querySelector(selector);
  const details = el && el.tagName === "SUMMARY" ? el.parentElement : null;
  if (details && details.open) details.open = false;
})`;

// A menu's items unmount when it closes: after reopening it, find the child
// again by its label and mark it. The same label can be on screen twice (the
// floating background-work card and the composer's roster list the same
// rows): prefer the copy that is on top at its centre, the one the reopened
// menu holds, over an earlier copy it covers.
const REMARK_CHILD = `((childId, name) => {
  const visible = ${VISIBLE_FN};
  const label = ${LABEL_FN};
  const onTop = (el) => {
    const r = el.getBoundingClientRect();
    const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    return !!hit && (el.contains(hit) || hit.contains(el));
  };
  const matches = [];
  for (const el of document.querySelectorAll('${TRIGGER_SELECTOR}')) {
    if (el.hasAttribute("data-sweep-trigger") || !visible(el) || label(el) !== name) continue;
    matches.push(el);
  }
  const pick = matches.find(onTop) || matches[0];
  if (!pick) return false;
  for (const stale of document.querySelectorAll('[data-sweep-child="' + childId + '"]')) stale.removeAttribute("data-sweep-child");
  pick.setAttribute("data-sweep-child", childId);
  return true;
})`;

// Why a trigger could not be clicked: "self" (it is on top, just not stable,
// e.g. a ticking timer), "modal" (an open modal dialog covers it), or what
// covers it.
const TRIGGER_HIT = `((selector) => {
  const label = ${LABEL_FN};
  const el = document.querySelector(selector);
  if (!el) return { state: "gone" };
  const r = el.getBoundingClientRect();
  const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
  if (!hit || el.contains(hit) || hit.contains(el)) return { state: "self" };
  // The hit is the modal or its backdrop wrapper (which holds the dialog).
  const MODAL = 'dialog[open], [aria-modal="true"], [role="dialog"], [role="alertdialog"]';
  const modal = hit.closest(MODAL) || hit.querySelector(MODAL);
  if (modal && !modal.contains(el)) return { state: "modal", by: label(modal) };
  return { state: "covered", by: label(hit) };
})`;

type CheckResult = {
  checked: number;
  shown: number;
  overlays: string[];
  failures: Omit<PopoverFailure, "trigger">[];
  children: string[];
};

/** shotPrefix: also save a PNG of the page with each overlay open (`<prefix>-<n>.png`). */
export async function sweepPopovers(page: Page, shotPrefix?: string): Promise<PopoverSweepReport> {
  const viewport = page.viewportSize() ?? { width: 0, height: 0 };
  const url = page.url();
  const report: PopoverSweepReport = {
    viewport,
    triggers: 0,
    overlaysChecked: 0,
    opened: [],
    skipped: [],
    failures: [],
  };
  const record = (trigger: string, result: CheckResult) => {
    report.overlaysChecked += result.checked;
    report.opened.push({ trigger, overlays: result.overlays });
    for (const failure of result.failures) report.failures.push({ trigger, ...failure });
  };

  // A dialog the scene renders open never gets a trigger click: judge it now.
  const atLoad = (await page.evaluate(`${CHECK_OVERLAYS}("open", null, null)`)) as CheckResult;
  if (atLoad.checked > 0) record("(open at load)", atLoad);

  // Behind a modal dialog there is nothing to click, so do not wait for a click to time out (3 s a
  // trigger): one the scene arrived with stays, and one the sweep opened has had its Escape.
  const stuckOpen = new Set(atLoad.overlays);
  const behindModal = async (selector: string, name: string): Promise<boolean> => {
    const cover = async () => {
      const hit = (await page.evaluate(`${TRIGGER_HIT}(${JSON.stringify(selector)})`)) as { state: string; by?: string };
      return hit.state === "modal" ? (hit.by ?? "a dialog") : null;
    };
    let dialog = await cover();
    for (let attempt = 0; dialog && !stuckOpen.has(dialog) && attempt < 20; attempt += 1) {
      await page.waitForTimeout(100);
      dialog = await cover();
    }
    if (!dialog) return false;
    if (!stuckOpen.has(dialog)) {
      stuckOpen.add(dialog);
      report.failures.push({
        trigger: name,
        overlay: dialog,
        rule: "never-closed",
        detail: "still open after Escape, so nothing behind it was checked",
      });
    }
    report.skipped.push(`${name}: behind an open dialog`);
    return true;
  };

  // Click a trigger, judge what it opened, then put the page back.
  const openAndCheck = async (
    selector: string,
    name: string,
    parent: string | null,
    shot: string,
  ): Promise<CheckResult | null> => {
    if (await behindModal(selector, name)) return null;
    const trigger = page.locator(selector);
    await page.evaluate(SNAPSHOT_VISIBLE);
    try {
      await trigger.click({ timeout: 3_000 });
    } catch {
      const hit = (await page.evaluate(`${TRIGGER_HIT}(${JSON.stringify(selector)})`)) as {
        state: "self" | "modal" | "covered" | "gone";
        by?: string;
      };
      if (hit.state === "self") {
        await trigger.click({ force: true, timeout: 3_000 });
      } else if (hit.state === "covered") {
        // A sticky composer over a row that a still-settling transcript has not
        // finished scrolling clear of is not a stuck trigger: centre it, let the
        // layout settle, and judge again. A row that stays covered still fails.
        await trigger.evaluate((el) => el.scrollIntoView({ block: "center" })).catch(() => undefined);
        await page.waitForTimeout(400);
        const again = (await page.evaluate(`${TRIGGER_HIT}(${JSON.stringify(selector)})`)) as {
          state: "self" | "modal" | "covered" | "gone";
          by?: string;
        };
        if (again.state === "self") {
          await trigger.click({ force: true, timeout: 3_000 });
        } else {
          report.failures.push({ trigger: name, overlay: name, rule: "unreachable", detail: `trigger covered by ${again.by ?? hit.by}` });
          return null;
        }
      } else if (hit.state === "modal" || hit.state === "gone") {
        report.skipped.push(`${name}: ${hit.state === "modal" ? "behind an open dialog" : "gone before its turn"}`);
        return null;
      } else {
        report.failures.push({ trigger: name, overlay: name, rule: "unreachable", detail: `trigger covered by ${hit.by}` });
        return null;
      }
    }
    // A trigger that declares a popup may open it after a fetch (Show resume
    // command): wait up to 8 s for something to appear before judging. A CI
    // runner running two Chromiums took over 2 s for a mocked fetch once.
    const expectsPopup = (await page.evaluate(
      `!!document.querySelector(${JSON.stringify(selector)})?.matches('[aria-haspopup]:not([aria-haspopup="false"])')`,
    )) as boolean;
    let result: CheckResult = { checked: 0, shown: 0, overlays: [], failures: [], children: [] };
    for (let attempt = 0; attempt < (expectsPopup ? 53 : 2); attempt += 1) {
      await page.waitForTimeout(150);
      if (page.url() !== url) {
        report.skipped.push(`${name}: navigated away`);
        await page.goBack().catch(() => undefined);
        return null;
      }
      result = (await page.evaluate(`${CHECK_OVERLAYS}("new", ${JSON.stringify(parent)}, ${JSON.stringify(selector)})`)) as CheckResult;
      if (result.checked > 0) break;
    }
    if (expectsPopup && result.shown === 0) {
      report.failures.push({
        trigger: name,
        overlay: name,
        rule: "never-opened",
        detail: "declares aria-haspopup but nothing appeared within 8 s",
      });
    }
    record(name, result);
    if (shotPrefix && result.checked > 0) {
      await page.screenshot({ path: `${shotPrefix}-${shot}.png` });
    }
    return result;
  };
  // Escape for menus and dialogs, then close a <details> directly, then a
  // second click for a toggle that ignores Escape.
  const close = async (selector: string) => {
    await page.keyboard.press("Escape");
    await page.evaluate(`${CLOSE_DETAILS}(${JSON.stringify(selector)})`);
    const trigger = page.locator(selector);
    if ((await trigger.count()) > 0 && (await trigger.getAttribute("aria-expanded")) === "true") {
      await trigger.click({ timeout: 2_000 }).catch(() => undefined);
    }
    await page.waitForTimeout(100);
  };

  const triggers = (await page.evaluate(MARK_TRIGGERS)) as string[];
  report.triggers = triggers.length;
  for (let index = 0; index < triggers.length; index += 1) {
    const selector = `[data-sweep-trigger="${index}"]`;
    if ((await page.locator(selector).count()) === 0 || !(await page.locator(selector).isVisible())) {
      report.skipped.push(`${triggers[index]}: gone before its turn`);
      continue;
    }
    const result = await openAndCheck(selector, triggers[index], String(index), String(index));
    if (result === null) {
      if (page.url() !== url) break;
      continue;
    }
    await close(selector);

    // One level down: a declared trigger inside the menu just opened.
    report.triggers += result.children.length;
    for (let child = 0; child < result.children.length; child += 1) {
      const childSelector = `[data-sweep-child="${index}.${child}"]`;
      const childName = `${triggers[index]} > ${result.children[child]}`;
      if (!(await page.locator(childSelector).isVisible().catch(() => false))) {
        // A child that only expands inline leaves its menu open, and reopening the menu lost the
        // later children's marks: clicking the trigger again would close it.
        const stillOpen = await page.evaluate(
          `${REMARK_CHILD}(${JSON.stringify(`${index}.${child}`)}, ${JSON.stringify(result.children[child])})`,
        );
        if (!stillOpen) await page.locator(selector).click({ timeout: 5_000 }).catch(() => undefined);
        // A reopened modal may render its contents a beat later (a loaded CI
        // guest took over 200 ms): look for the child for up to 5 s.
        for (let attempt = 0; attempt < 33; attempt += 1) {
          await page.waitForTimeout(150);
          const found = await page.evaluate(
            `${REMARK_CHILD}(${JSON.stringify(`${index}.${child}`)}, ${JSON.stringify(result.children[child])})`,
          );
          if (found) break;
        }
      }
      if (!(await page.locator(childSelector).isVisible().catch(() => false))) {
        report.failures.push({
          trigger: childName,
          overlay: result.overlays.join(", "),
          rule: "unreachable",
          detail: "the menu holding this trigger did not reopen",
        });
        continue;
      }
      const childResult = await openAndCheck(childSelector, childName, null, `${index}-${child}`);
      if (childResult === null && page.url() !== url) break;
      // Close only the child, so its menu stays open for the next one:
      // Escape would close the menu (or modal) too and force a reopen,
      // which a loaded CI runner could not always render in time.
      await page.evaluate(`${CLOSE_DETAILS}(${JSON.stringify(childSelector)})`);
      const childTrigger = page.locator(childSelector);
      if ((await childTrigger.count()) > 0 && (await childTrigger.getAttribute("aria-expanded")) === "true") {
        await childTrigger.click({ timeout: 2_000 }).catch(() => undefined);
      }
      if (childResult && childResult.checked > 0) await page.keyboard.press("Escape");
      await page.waitForTimeout(100);
    }
    if (result.children.length > 0) await close(selector);
    if (page.url() !== url) break;
  }
  return report;
}
