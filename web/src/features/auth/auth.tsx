import { createContext, useCallback, useContext, useEffect, type ReactNode } from 'react';
import { config } from '@/shared/lib/config';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Navigate, useLocation } from 'react-router';
import { toast } from 'react-hot-toast';
import { AUTH_REQUEST_TIMEOUT_MS } from '@/shared/auth/authFetch';
import { buildLoginUrl } from '@/shared/auth/loginRedirect';
import { requestNativeAuth, supportsNativeAuthBridge } from '@/shared/auth/nativeAuthBridge';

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
  token: string;
  token_type: string;
}


interface AuthContextType {
  user: User | null;
  isAuthenticated: boolean;
  isLoading: boolean;
  /** Why /auth/status could not answer; null when it did. */
  authError: AuthFailure | null;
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

// HTTP status (0 when the server could not be reached) and the server's
// `detail.code`, so the "can't reach the server" screen can show both.
export interface AuthFailure {
  status: number;
  code: string | null;
}

class HttpError extends Error {
  status: number;
  code: string | null;
  constructor(message: string, status: number, code: string | null = null) {
    super(message);
    this.name = 'HttpError';
    this.status = status;
    this.code = code;
  }
}

function toAuthFailure(error: unknown): AuthFailure | null {
  if (!error) return null;
  if (error instanceof HttpError) return { status: error.status, code: error.code };
  return { status: 0, code: null };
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
async function loginWithGoogle(idToken: string): Promise<TokenData> {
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

  return readAuthJson<TokenData>(response);
}

async function loginWithPassword(password: string): Promise<TokenData> {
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
  return readAuthJson<TokenData>(response);
}

type AuthStatusResponse = {
  authenticated: boolean;
  user: User | null;
};

// One GET /auth/status decides everything: a user, no user, or an error.
async function getCurrentUser(): Promise<User | null> {
  const response = await fetchAuth(`${config.apiBaseUrl}/auth/status`, {
    credentials: 'include',
  });
  if (!response.ok) {
    let code: string | null = null;
    try {
      const body = await readAuthJson<{ detail?: { code?: unknown } }>(response);
      if (typeof body?.detail?.code === 'string') code = body.detail.code;
    } catch {
      // No JSON body (a proxy page): the status alone is shown.
    }
    throw new HttpError(`Failed to get auth status (${response.status})`, response.status, code);
  }
  const data = await readAuthJson<AuthStatusResponse>(response);
  return data.authenticated ? data.user : null;
}

/** Returns whether this browser is signed out afterwards. */
async function logoutFromServer(everywhere: boolean): Promise<boolean> {
  const suffix = everywhere ? '?everywhere=true' : '';
  try {
    const response = await fetchAuth(`${config.apiBaseUrl}/auth/logout${suffix}`, {
      method: 'POST',
      credentials: 'include', // Required to clear the cookie
      headers: { 'X-Longhouse-Auth': '1' },
    });
    if (response.headers.has(SIGNED_OUT_HEADER)) setLogoutIntent();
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
      authError: null,
      login: async () => ({ token: '', token_type: 'bearer' }),
      loginPassword: async () => ({ token: '', token_type: 'bearer' }),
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
      authError: null,
      login: async () => ({ token: '', token_type: 'bearer' }),
      loginPassword: async () => ({ token: '', token_type: 'bearer' }),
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
    authError: toAuthFailure(authError),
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
    // One short retry for a network error or 5xx (a deploy restarting), then
    // the guard shows the error.
    retry: (failureCount, err) =>
      failureCount < 1 && (!(err instanceof HttpError) || err.status >= 500),
    retryDelay: 1000,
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

const FULL_SCREEN_STYLE = {
  display: 'flex',
  flexDirection: 'column',
  alignItems: 'center',
  justifyContent: 'center',
  gap: '1rem',
  height: '100vh',
  fontSize: '1.2rem',
  background: 'linear-gradient(135deg, #120B09 0%, #1A1410 100%)',
  color: 'rgba(243, 234, 217, 0.7)',
} as const;

// Three states: signed in (the app), signed out (login redirect), and
// "can't reach the server". Loading shows only while the first /auth/status
// request is in flight.
export function AuthGuard({ children }: AuthGuardProps) {
  const { isAuthenticated, isLoading, authError, refreshAuth } = useAuth();
  const location = useLocation();

  // Skip auth guard if authentication is not real (dev/demo modes)
  if (!config.authEnabled || config.demoMode) {
    return <>{children}</>;
  }

  if (isAuthenticated) return <>{children}</>;

  if (isLoading) {
    return <div style={FULL_SCREEN_STYLE}>Loading...</div>;
  }

  if (authError) {
    return (
      <div style={FULL_SCREEN_STYLE} role="alert">
        <div>Can't reach the server</div>
        <div style={{ fontSize: '0.9rem' }}>
          {authError.status ? `HTTP ${authError.status}` : 'No response'}
          {authError.code ? ` (${authError.code})` : ''}
        </div>
        <button type="button" onClick={() => void refreshAuth()}>Retry</button>
      </div>
    );
  }

  const returnTo = location.pathname + location.search + location.hash;
  if (supportsNativeAuthBridge()) {
    return <NativeAuthHandoff returnTo={returnTo} />;
  }
  return <Navigate to={buildLoginUrl(returnTo)} replace />;
}
