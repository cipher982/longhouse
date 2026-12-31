import fs from 'fs';
import path from 'path';
import { fileURLToPath } from 'url';
import { test, expect } from '@playwright/test';

type OnboardingCTA = {
  label: string;
  selector: string;
};

type OnboardingContract = {
  primary_route?: string;
  cta_buttons?: OnboardingCTA[];
};

const CONTRACT_PATTERN = /<!-- onboarding-contract:start -->\s*```json\s*([\s\S]*?)\s*```\s*<!-- onboarding-contract:end -->/;

function loadOnboardingContract(): OnboardingContract {
  const currentDir = path.dirname(fileURLToPath(import.meta.url));
  let dir = currentDir;
  for (let i = 0; i < 10; i += 1) {
    const candidate = path.join(dir, 'README.md');
    if (fs.existsSync(candidate)) {
      const content = fs.readFileSync(candidate, 'utf8');
      const match = content.match(CONTRACT_PATTERN);
      if (match) {
        return JSON.parse(match[1].trim());
      }
    }
    const parent = path.dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  throw new Error('Onboarding contract block missing in README.md');
}

test('sign in, find the installer and create and revoke a server command', async ({ page, isMobile }, info) => {
  const contract = loadOnboardingContract();
  await page.goto(contract.primary_route || '/timeline');
  await page.locator('#longhouse-password').fill('synthetic-onboarding');
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Connect your first machine' })).toBeVisible();
  const origin = new URL(page.url()).origin;
  const command = page.getByTestId('connect-machine-command');
  if (isMobile) {
    await expect(page.getByTestId('connect-machine-address')).toHaveText(origin);
    await expect(command).toBeHidden();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    await page.getByText('Show computer setup instructions').click();
  } else {
    for (const cta of contract.cta_buttons || []) {
      await expect(page.locator(cta.selector).first()).toBeVisible();
    }
  }
  await expect(command).toBeVisible();
  await expect(command).toHaveText(`curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL='${origin}' bash`);
  await page.getByRole('button', { name: 'Check connection' }).click();
  await expect(page.getByText(/No machine yet/)).toBeVisible();
  await page.getByRole('link', { name: 'Create a server command' }).click();
  await page.getByTestId('devices-create-token').click();
  const name = info.project.name;
  await page.getByLabel('Device name').fill(name);
  await page.getByRole('button', { name: 'Create command' }).click();
  const reveal = page.getByTestId('connect-server-command');
  await expect(reveal).toBeVisible();
  const server = await reveal.locator('code').innerText();
  expect(server.includes(`LONGHOUSE_URL='${origin}'`)).toBe(true);
  expect(server.includes(`LONGHOUSE_MACHINE_NAME='${name}'`)).toBe(true);
  expect(/LONGHOUSE_DEVICE_TOKEN='zdt_[^']+'/.test(server)).toBe(true);
  await reveal.getByRole('button', { name: 'Copy' }).click();
  await expect(page.getByText(/Command copied\.|Select the command and copy it manually/)).toBeVisible();
  await page.getByRole('button', { name: 'Dismiss', exact: true }).click();
  const row = page.getByRole('row').filter({ hasText: name });
  await row.getByRole('button', { name: 'Revoke machine' }).click();
  await page.getByRole('alertdialog').getByRole('button', { name: 'Revoke machine' }).click();
  await expect(row).toHaveCount(0);
});
