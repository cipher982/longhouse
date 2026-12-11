import { useNavigate } from "react-router";
import { config } from "@/shared/lib/config";
import { LandingHeader, type LandingNavLink } from "../landing/LandingHeader";
import { SIGN_IN_URL, SIGNUP_URL } from "../landing/links";

const BLOG_NAV_LINKS: LandingNavLink[] = [
  { label: "Home", href: "/" },
  { label: "Docs", href: "/docs" },
];

export function BlogHeader() {
  const navigate = useNavigate();

  const handleSignIn = () => {
    if (config.demoMode) {
      window.location.href = SIGN_IN_URL;
      return;
    }
    navigate("/login");
  };

  return (
    <LandingHeader
      navLinks={BLOG_NAV_LINKS}
      onSignIn={handleSignIn}
      onGetStarted={() => window.location.assign(SIGNUP_URL)}
    />
  );
}
