// Public TestFlight link for the iOS beta (iPhone only). Publishing is scripted in
// scripts/ops/testflight.py; the link is stable across builds.
export const IOS_TESTFLIGHT_URL = "https://testflight.apple.com/join/CmEd5kY7";

// Hosted accounts live on the public site itself (the control plane serves these
// paths on longhouse.ai). Absolute, and always a full page load: the marketing
// pages also render on self-hosted servers, which have no account pages.
export const SIGNUP_URL = "https://longhouse.ai/signup";
export const SIGN_IN_URL = "https://longhouse.ai/login";
