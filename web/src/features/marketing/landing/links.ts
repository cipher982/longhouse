// Public TestFlight link for the iOS beta (iPhone only). Publishing is scripted in
// scripts/ops/testflight.py; the link is stable across builds.
export const IOS_TESTFLIGHT_URL = "https://testflight.apple.com/join/CmEd5kY7";

// The newest notarized Mac app, straight from GitHub Releases. The public site
// is static files, so it has no /download/macos route (only a Runtime Host does).
export const MAC_DOWNLOAD_URL =
  "https://github.com/cipher982/longhouse/releases/latest/download/Longhouse-macos-arm64.dmg";

// Hosted accounts live on the public site itself (the control plane serves these
// paths on longhouse.ai). Absolute, and always a full page load: the marketing
// pages also render on self-hosted servers, which have no account pages.
export const SIGNUP_URL = "https://longhouse.ai/signup";
export const BILLING_URL = "https://longhouse.ai/dashboard?manage=1";
// The Stripe promotion code that makes Hosted free for beta testers. Stripe holds
// its seat limit; when the seats are gone, remove the copy that names it.
export const BETA_CODE = "LONGHOUSEBETA";
export const SIGN_IN_URL = "https://longhouse.ai/login";

// The legal pages are the control plane's too, for the same reason.
export const TERMS_URL = "https://longhouse.ai/terms";
export const PRIVACY_URL = "https://longhouse.ai/privacy";

// The self-host path: install the server on your own machine.
export const SELF_HOST_GUIDE_PATH = "/docs/quickstart#self-host";
