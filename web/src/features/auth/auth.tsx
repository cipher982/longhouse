import { createContext, useCallback, useContext, useEffect, type ReactNode } from 'react';
import { config } from '@/shared/lib/config';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Navigate, useLocation } from 'react-router';
import { toast } from 'react-hot-toast';
import {
  AUTH_REQUEST_TIMEOUT_MS,
  noteAccessExpiry,
  refreshAccessToken,
  RefreshUnavailableError,
  withRefreshesStopped,
} from '@/shared/auth/auth-refresh';
import { buildLoginUrl } from '@/shared/auth/loginRedirect';
import { requestNativeAuth, supportsNativeAuthBridge } from '@/shared/auth/nativeAuthBridge';
import { useServiceHealth, isServiceUnavailable } from './useServiceHealth';
import { ReconnectingBanner, ServiceUnavailable } from './ServiceUnavailable';

// Types from our API
interface User {
  id: number;
  email: string;
  display_name?: string | null;
  avatar_url?: string | null;
  is_active: boolean;
  created_at: string;
  last_login?: string | null;
  prefs?: Record<string, unknown> | null;
  role?: string; // ADMIN or USER
}
interface TokenData {
  access_token: string;
  expires_in: number;
}


interface AuthContextType {
  user: User | null;
  isAuthenticated: boolean;
  isLoading: boolean;
  authUnavailable: boolean;
  authRetryCount: number;
  login: (idToken: string) => Promise<TokenData>;
  loginPassword: (password: string) => Promise<TokenData>;
  logout: (everywhere?: boolean) => Promise<boolean>;
  refreshAuth: () => Promise<void>;
}

const AuthContext = createContext<AuthContextType | null>(null);
export const CURRENT_USER_QUERY_KEY = ['current-user'] as const;
export const AUTH_METHODS_QUERY_KEY = ['auth-methods'] as const;

// Set by an explicit sign-out. It only keeps the sign-in page from starting a
// new login by itself, and tells other tabs. Whether someone is signed in is
// always the server's answer.
const LOGGED_OUT_KEY = 'longhouse:logged-out';
const SIGNED_OUT_HEADER = 'x-longhouse-signed-out';

export function hasLogoutIntent(): boolean {
  try {
    return window.localStorage.getItem(LOGGED_OUT_KEY) === '1';
  } catch {
    return false;
  }
}

function setLogoutIntent(): void {
  try {
    window.localStorage.setItem(LOGGED_OUT_KEY, '1');
  } catch {
    // Without storage the sign-in page opens the account login, which asks anyway.
  }
}

export function clearLogoutIntent(): void {
  try {
    window.localStorage.removeItem(LOGGED_OUT_KEY);
  } catch {
    // Storage is disabled, so nothing was set.
  }
}

// Custom error class that includes HTTP status for retry logic
class HttpError extends Error {
  status: number;
  constructor(message: string, status: number) {
    super(message);
    this.name = 'HttpError';
    this.status = status;
  }
}

async function fetchAuth(input: RequestInfo | URL, init: RequestInit = {}): Promise<Response> {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), AUTH_REQUEST_TIMEOUT_MS);
  let onAbort: (() => void) | undefined;
  if (init.signal) {
    onAbort = () => controller.abort();
    if (init.signal.aborted) controller.abort();
    else init.signal.addEventListener('abort', onAbort, { once: true });
  }
  try {
    return await fetch(input, { ...init, signal: controller.signal });
  } catch (error) {
    if (error instanceof DOMException && error.name === 'AbortError') {
      throw new HttpError('Authentication service temporarily unavailable', 503);
    }
    throw error;
  } finally {
    clearTimeout(timeout);
    if (onAbort && init.signal) init.signal.removeEventListener('abort', onAbort);
  }
}
async function withAuthBodyDeadline<T>(operation: () => Promise<T>): Promise<T> {
  let timeout: number | undefined;
  try {
    return await Promise.race([
      operation(),
      new Promise<T>((_, reject) => {
        timeout = window.setTimeout(
          () => reject(new HttpError('Authentication service temporarily unavailable', 503)),
          AUTH_REQUEST_TIMEOUT_MS,
        );
      }),
    ]);
  } finally {
    clearTimeout(timeout);
  }
}

function readAuthJson<T>(response: Response): Promise<T> {
  return withAuthBodyDeadline(() => response.json() as Promise<T>);
}

function readAuthText(response: Response): Promise<string> {
  return withAuthBodyDeadline(() => response.text());
}


// API functions - all use credentials: 'include' for cookie auth
async function loginWithGoogle(idToken: string): Promise<{ access_token: string; expires_in: number }> {
  const response = await fetchAuth(`${config.apiBaseUrl}/auth/google`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-Longhouse-Auth': '1',
    },
    credentials: 'include', // Required for cookie to be set
    body: JSON.stringify({ id_token: idToken }),
  });

  if (!response.ok) {
    const error = await readAuthText(response);
    throw new HttpError(error || 'Login failed', response.status);
  }

  return readAuthJson<{ access_token: string; expires_in: number }>(response);
}

async function loginWithPassword(password: string): Promise<{ access_token: string; expires_in: number }> {
  const response = await fetchAuth(`${config.apiBaseUrl}/auth/password`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-Longhouse-Auth': '1',
    },
    credentials: 'include',
    body: JSON.stringify({ password }),
  });
  if (!response.ok) {
    const error = await readAuthText(response);
    throw new HttpError(error || 'Login failed', response.status);
  }
  return readAuthJson<{ access_token: string; expires_in: number }>(response);
}

type AuthStatusResponse = {
  authenticated: boolean;
  user: User | null;
  /** Seconds left on the HttpOnly access cookie; null without one (auth disabled, bearer). */
  access_expires_in?: number | null;
};

async function fetchSignedInUser(): Promise<User | null> {
  const response = await fetchAuth(`${config.apiBaseUrl}/auth/status`, {
    credentials: 'include',
  });
  if (!response.ok) {
    throw new HttpError(`Failed to get auth status (${response.status})`, response.status);
  }
  const data = await readAuthJson<AuthStatusResponse>(response);
  if (!data.authenticated) return null;
  // Refresh before the cookie lapses instead of after the first 401.
  noteAccessExpiry(data.access_expires_in);
  return data.user;
}

async function getCurrentUser(): Promise<User | null> {
  const user = await fetchSignedInUser();
  if (user) return user;

  // A browser access cookie is intentionally short-lived. Share the same
  // single-flight refresh as API calls before treating the user as signed out.
  let refreshed: boolean;
  try {
    refreshed = await refreshAccessToken();
  } catch (error) {
    if (error instanceof RefreshUnavailableError) {
      throw new HttpError('Authentication service temporarily unavailable', 503);
    }
    throw error;
  }
  return refreshed ? fetchSignedInUser() : null;
}

/** Returns whether this browser is signed out afterwards. */
async function logoutFromServer(everywhere: boolean): Promise<boolean> {
  const suffix = everywhere ? '?everywhere=1' : '';
  try {
    const response = await withRefreshesStopped(async () => {
      const result = await fetchAuth(`${config.apiBaseUrl}/auth/logout${suffix}`, {
        method: 'POST',
        credentials: 'include', // Required to clear the cookie
        headers: { 'X-Longhouse-Auth': '1' },
      });
      // Before another tab can refresh, fail and start a new sign-in by itself.
      if (result.headers.has(SIGNED_OUT_HEADER)) setLogoutIntent();
      return result;
    });
    // The server clears this browser's cookies even when it could not revoke the
    // session. A proxy error carries no such header: the server never saw it.
    if (response.headers.has(SIGNED_OUT_HEADER)) {
      if (!response.ok) {
        toast.error(
          everywhere
            ? 'Signed out here. Other devices may still be signed in.'
            : 'Signed out here, but the session could not be ended on the server.',
        );
      }
      return true;
    }
  } catch {
    // Unreachable: the cookies are still in this browser.
  }
  toast.error('Could not reach Longhouse. You are still signed in.');
  return false;
}

interface AuthProviderProps {
  children: ReactNode;
}

export function AuthProvider({ children }: AuthProviderProps) {
  // Dev mode: auth disabled, no user
  if (!config.authEnabled) {
    const value: AuthContextType = {
      user: null,
      isAuthenticated: false,
      isLoading: false,
      authUnavailable: false,
      authRetryCount: 0,
      login: async () => ({ access_token: '', expires_in: 0 }),
      loginPassword: async () => ({ access_token: '', expires_in: 0 }),
      logout: async () => true,
      refreshAuth: async () => {},
    };

    return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
  }

  // Demo mode: synthetic user, no real auth
  if (config.demoMode) {
    const value: AuthContextType = {
      user: {
        id: 0,
        email: 'demo@longhouse.ai',
        display_name: 'Demo User',
        avatar_url: null,
        is_active: true,
        created_at: new Date().toISOString(),
        last_login: null,
        role: 'USER',
      },
      isAuthenticated: true,
      isLoading: false,
      authUnavailable: false,
      authRetryCount: 0,
      login: async () => ({ access_token: '', expires_in: 0 }),
      loginPassword: async () => ({ access_token: '', expires_in: 0 }),
      logout: async () => true,
      refreshAuth: async () => {},
    };

    return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
  }

  return <AuthProviderInner>{children}</AuthProviderInner>;
}

function AuthProviderInner({ children }: AuthProviderProps) {
  const queryClient = useQueryClient();
  const clearLocalAuth = useCallback(async () => {
    await queryClient.cancelQueries({ queryKey: CURRENT_USER_QUERY_KEY });
    queryClient.removeQueries({
      predicate: (query) => query.queryKey[0] !== CURRENT_USER_QUERY_KEY[0],
    });
    queryClient.setQueryData(CURRENT_USER_QUERY_KEY, null);
    window.dispatchEvent(new Event('longhouse-auth-logout'));
  }, [queryClient]);

  useEffect(() => {
    const onStorage = (event: StorageEvent) => {
      if (event.key === LOGGED_OUT_KEY && event.newValue === '1') void clearLocalAuth();
    };
    window.addEventListener('storage', onStorage);
    return () => window.removeEventListener('storage', onStorage);
  }, [clearLocalAuth]);

  const {
    data: userData,
    isLoading,
    error: authError,
    failureCount: authRetryCount,
    refetch,
  } = useCurrentUserQuery();

  useEffect(() => {
    if (userData) clearLogoutIntent();
  }, [userData]);

  const loginMutation = useMutation({
    mutationFn: loginWithGoogle,
    onSuccess: async () => {
      await refetch();
    },
    onError: (error: Error) => {
      toast.error(`Login failed: ${error.message}`);
    },
  });
  const passwordLoginMutation = useMutation({
    mutationFn: loginWithPassword,
    onSuccess: async () => {
      await refetch();
    },
    onError: (error: Error) => {
      toast.error(`Login failed: ${error.message}`);
    },
  });
  const login = async (idToken: string): Promise<TokenData> => {
    return loginMutation.mutateAsync(idToken);
  };
  const loginPassword = async (password: string): Promise<TokenData> => {
    return passwordLoginMutation.mutateAsync(password);
  };
  const logout = async (everywhere = false): Promise<boolean> => {
    if (!(await logoutFromServer(everywhere))) return false;
    await clearLocalAuth();
    return true;
  };

  const refreshAuth = async () => {
    // Refetch auth status from server
    await refetch();
  };

  const value: AuthContextType = {
    user: userData ?? null,
    isAuthenticated: Boolean(userData),
    isLoading,
    authUnavailable: isServiceUnavailable(authError),
    authRetryCount,
    login,
    loginPassword,
    logout,
    refreshAuth,
  };

  return (
    <AuthContext.Provider value={value}>
      {children}
    </AuthContext.Provider>
  );
}

export function useAuth(): AuthContextType {
  const context = useContext(AuthContext);
  if (!context) {
    throw new Error('useAuth must be used within an AuthProvider');
  }
  return context;
}
export function useCurrentUserQuery() {
  return useQuery<User | null>({
    queryKey: CURRENT_USER_QUERY_KEY,
    queryFn: getCurrentUser,
    enabled: true,
    retry: (failureCount, err) => {
      if (isServiceUnavailable(err)) {
        return failureCount < 5;
      }
      return false;
    },
    retryDelay: (attemptIndex) => Math.min(1000 * Math.pow(2, attemptIndex), 10000),
  });
}
function NativeAuthHandoff({ returnTo }: { returnTo: string }) {
  useEffect(() => {
    clearLogoutIntent();
    requestNativeAuth(returnTo);
  }, [returnTo]);

  return (
    <div style={{
      display: 'flex', alignItems: 'center', justifyContent: 'center',
      height: '100vh', fontSize: '1.2rem',
      background: 'linear-gradient(135deg, #120B09 0%, #1A1410 100%)',
      color: 'rgba(243, 234, 217, 0.7)',
    }}>
      Returning to sign in...
    </div>
  );
}

// Global Google Sign-In SDK type augmentation (used by LoginPage)
declare global {
  interface Window {
    google?: {
      accounts: {
        id: {
          initialize: (config: { client_id: string; callback: (response: { credential: string }) => void }) => void;
          renderButton: (element: HTMLElement, options: { theme: string; size: string }) => void;
        };
        oauth2?: {
          initCodeClient: (config: {
            client_id: string;
            scope: string;
            ux_mode: "popup";
            select_account?: boolean;
            callback: (response: { code?: string; error?: string; error_description?: string }) => void;
            error_callback?: (error: { type?: string; message?: string }) => void;
          }) => {
            requestCode: () => void;
          };
        };
      };
    };
  }
}

// Auth methods response type
export interface AuthMethods {
  google: boolean;
  password: boolean;
  sso: boolean;
  sso_url: string | null;
  sso_login_url?: string | null;
}
export function useAuthMethods() {
  return useQuery<AuthMethods>({
    queryKey: AUTH_METHODS_QUERY_KEY,
    queryFn: getAuthMethods,
    staleTime: 5 * 60 * 1000,
  });
}

// Fetch available authentication methods from the backend. A failed discovery
// request is a real service error, not evidence that this tenant is self-hosted:
// falling back to local methods can strand hosted users on a login spinner or
// send them down a disabled path.
async function getAuthMethods(): Promise<AuthMethods> {
  const response = await fetchAuth(`${config.apiBaseUrl}/auth/methods`, {
    credentials: 'include',
  });
  if (!response.ok) {
    throw new HttpError(`Failed to discover authentication methods (${response.status})`, response.status);
  }
  return readAuthJson<AuthMethods>(response);
}

// Auth guard component — redirects unauthenticated users to /login
interface AuthGuardProps {
  children: ReactNode;
  clientId?: string; // kept for API compat, unused after LoginOverlay removal
}

export function AuthGuard({ children }: AuthGuardProps) {
  const {
    isAuthenticated,
    isLoading,
    authUnavailable,
    authRetryCount,
    refreshAuth,
  } = useAuth();
  const { status: serviceStatus, retryCount, retry } = useServiceHealth();
  const location = useLocation();

  // Skip auth guard if authentication is not real (dev/demo modes)
  if (!config.authEnabled || config.demoMode) {
    return <>{children}</>;
  }

  // Someone already signed in keeps the app they were using through a restart:
  // the pages hold their rows and retry on their own, so a failed health check
  // or a failed session refresh shows a banner instead of replacing everything.
  if (isAuthenticated && (serviceStatus === 'unavailable' || authUnavailable)) {
    return (
      <>
        <ReconnectingBanner onRetry={() => { retry(); void refreshAuth(); }} />
        {children}
      </>
    );
  }
  if (isAuthenticated && serviceStatus === 'checking') {
    return <>{children}</>;
  }

  // Show service unavailable screen when backend is not reachable
  if (serviceStatus === 'unavailable' || serviceStatus === 'checking') {
    // One failed check is usually a deploy restarting the tenant, which is
    // over in seconds; keep the plain loading screen until a retry fails too.
    if (retryCount <= 1) {
      return (
        <div style={{
          display: 'flex', alignItems: 'center', justifyContent: 'center',
          height: '100vh', fontSize: '1.2rem',
          background: 'linear-gradient(135deg, #120B09 0%, #1A1410 100%)',
          color: 'rgba(243, 234, 217, 0.7)',
        }}>
          Loading...
        </div>
      );
    }
    return <ServiceUnavailable retryCount={retryCount} onRetry={retry} />;
  }

  // A healthy tenant can still be unable to reach the CP refresh authority.
  // Keep that state distinct from anonymous so a transient outage never
  // redirects the user into a fresh login handoff.
  if (authUnavailable) {
    return <ServiceUnavailable retryCount={authRetryCount} onRetry={() => void refreshAuth()} />;
  }
  if (isLoading) {
    return (
      <div style={{
        display: 'flex', alignItems: 'center', justifyContent: 'center',
        height: '100vh', fontSize: '1.2rem',
        background: 'linear-gradient(135deg, #120B09 0%, #1A1410 100%)',
        color: 'rgba(243, 234, 217, 0.7)',
      }}>
        Loading...
      </div>
    );
  }

  if (!isAuthenticated) {
    const returnTo = location.pathname + location.search + location.hash;
    if (supportsNativeAuthBridge()) {
      return <NativeAuthHandoff returnTo={returnTo} />;
    }
    return <Navigate to={buildLoginUrl(returnTo)} replace />;
  }

  return <>{children}</>;
}
