/**
 * Shared test utilities for E2E tests
 *
 * These helpers are designed to be:
 * - DETERMINISTIC: Wait for specific conditions, not timeouts
 * - ISOLATED: Each operation is self-contained
 * - ROBUST: Handle race conditions properly
 */

import { type APIRequestContext } from '@playwright/test';

/** Clear this worker's Runtime Host. */
export async function resetDatabase(request: APIRequestContext): Promise<void> {
  const response = await request.post('/api/admin/reset-database', { data: { reset_type: 'clear_data' } });
  if (!response.ok()) {
    throw new Error(`Database reset failed: ${response.status()} ${await response.text()}`);
  }
}
