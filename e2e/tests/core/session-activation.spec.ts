import { test, expect } from "../fixtures";
import { resetDatabase } from "../test-utils";

test.describe("Session activation surfaces", () => {
  test.beforeEach(async ({ request }) => {
    await resetDatabase(request);
  });

  test("timeline keeps Machines one click away when no launch host exists", async ({
    page,
  }) => {
    await page.goto("/timeline");
    await page.waitForSelector('body[data-ready="true"]', { timeout: 15_000 });

    const machinesTab = page.getByTestId("global-machines-tab");
    await expect(machinesTab).toBeVisible();
    await expect(machinesTab).toHaveText("Machines");
    await machinesTab.click();

    await page.waitForURL("**/machines", { timeout: 10_000 });
    await page.waitForSelector('body[data-ready="true"]', { timeout: 15_000 });
  });
});
