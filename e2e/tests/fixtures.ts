import path from 'path';
import { test as base, type APIRequestContext, type Page } from '@playwright/test';
import { startRuntimeHost } from './runtime-host';
import { postRetryingUnavailable } from './retryable-post';

export type { Page };

async function mintDeviceToken(request: APIRequestContext, deviceId: string): Promise<string> {
  const response = await postRetryingUnavailable(request, '/api/devices/tokens', {
    data: { device_id: deviceId },
  });
  if (!response.ok()) {
    throw new Error(`Failed to mint device token: ${response.status()} ${await response.text()}`);
  }
  const token = (await response.json())?.token;
  if (typeof token !== 'string' || !token.startsWith('zdt_')) {
    throw new Error('Device token response has no token');
  }
  return token;
}

/**
 * Every Playwright worker has a Runtime Host of its own, so a test may clear or fill the database without
 * another worker seeing it. `request` calls that host with a device token; `page` opens it.
 */
export const test = base.extend<{ request: APIRequestContext }, { backendUrl: string }>({
  backendUrl: [
    async ({}, use, workerInfo) => {
      const host = await startRuntimeHost(
        path.join(process.env.LONGHOUSE_TEST_ROOT!, 'workers', String(workerInfo.workerIndex)),
      );
      await use(host.url);
      await host.stop();
    },
    { scope: 'worker', timeout: 60_000 },
  ],

  baseURL: async ({ backendUrl }, use) => use(backendUrl),

  request: async ({ playwright, backendUrl }, use) => {
    const bootstrap = await playwright.request.newContext({ baseURL: backendUrl, timeout: 30_000 });
    const token = await mintDeviceToken(bootstrap, 'playwright');
    await bootstrap.dispose();
    const request = await playwright.request.newContext({
      baseURL: backendUrl,
      extraHTTPHeaders: { 'X-Agents-Token': token },
      timeout: 30_000,
    });
    await use(request);
    await request.dispose();
  },
});

export { expect } from '@playwright/test';
