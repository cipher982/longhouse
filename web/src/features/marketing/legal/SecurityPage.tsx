import { Link } from "react-router";
import { SwarmLogo } from "@/shared/ui/SwarmLogo";
import { ShieldIcon, LockIcon, TrashIcon, KeyIcon } from "@/shared/ui/icons";
import { usePageMeta } from "@/shared/hooks/usePageMeta";
import { usePublicPageScroll } from "../usePublicPageScroll";
import { PRIVACY_URL, TERMS_URL } from "../landing/links";
import "./info-pages.css";

export default function SecurityPage() {
  const currentYear = new Date().getFullYear();

  usePublicPageScroll();
  usePageMeta({
    title: "Security - Longhouse",
    description:
      "How Longhouse protects your data: HTTPS on the hosted service and what that depends on when you self-host, sign-in, hashed and revocable device tokens, how long transcripts are kept, and responsible disclosure.",
  });

  return (
    <div className="info-page">
      <header className="info-page-header">
        <div className="info-page-header-inner">
          <Link to="/" className="info-page-back">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
              <path d="M19 12H5M12 19l-7-7 7-7" />
            </svg>
            Back to Home
          </Link>
          <Link to="/" className="info-page-brand">
            <SwarmLogo size={28} />
            <span className="info-page-brand-name">Longhouse</span>
          </Link>
        </div>
      </header>

      <main className="info-page-content">
        <h1 className="info-page-title">Security</h1>
        <p className="info-page-subtitle">
          How we approach security and protect your data.
        </p>

        <div className="security-highlights">
          <div className="security-highlight">
            <div className="security-highlight-icon">
              <ShieldIcon width={24} height={24} />
            </div>
            <h3>Encrypted Transport</h3>
            <p>HTTPS on hosted; your setup when self-hosted</p>
          </div>
          <div className="security-highlight">
            <div className="security-highlight-icon">
              <LockIcon width={24} height={24} />
            </div>
            <h3>Authentication</h3>
            <p>Password sign-in; OAuth on hosted</p>
          </div>
          <div className="security-highlight">
            <div className="security-highlight-icon">
              <KeyIcon width={24} height={24} />
            </div>
            <h3>Hashed Device Tokens</h3>
            <p>The server stores a hash, not the token</p>
          </div>
          <div className="security-highlight">
            <div className="security-highlight-icon">
              <TrashIcon width={24} height={24} />
            </div>
            <h3>Revocable Access</h3>
            <p>Revoke a device token anytime</p>
          </div>
        </div>

        <div className="legal-content">
          <h2>Transport</h2>
          <p>
            The hosted service is served only over HTTPS. Everything your browser and your machines
            send it (sign-in, device tokens, transcripts, control commands) travels encrypted.
          </p>
          <p>
            On your own server, encryption depends on how you expose it, and Longhouse does not add
            TLS for you. The browser uses whatever address you open: over a plain http:// address on
            your network, your password and sessions cross that network unencrypted.
          </p>
          <p>
            Native clients (the CLI, the Machine Agent, the macOS and iPhone apps) accept a plain http:// address
            only for loopback and for Tailscale addresses, because WireGuard already encrypts that
            link. A plain http:// address on your local network is refused unless you opt in
            explicitly, and then its device token and transcripts cross your network in the clear.
            Anything else needs https://. Put the instance behind TLS, or keep it on your tailnet.
          </p>

          <h2>Authentication</h2>
          <p>
            On your own server, authentication uses the password you configure for the instance.
            A local trial on loopback can run with sign-in disabled; binding beyond localhost
            without authentication is refused unless you explicitly opt in. The hosted service
            supports Google and GitHub OAuth sign-in as well as email and password. Longhouse
            never stores third-party passwords.
          </p>

          <h2>Device Tokens</h2>
          <p>
            Each machine you connect gets its own device token. The server stores only a SHA-256
            hash of it, never the token itself, and you can revoke a machine's tokens at any time in
            Settings &rarr; Devices.
          </p>

          <h2>What Sessions Contain</h2>
          <p>
            Longhouse stores agent transcripts as they were produced. It does not scrub secrets out
            of them, so anything your agent printed (keys, tokens, passwords) is in the archive.
            Anyone who can read your Longhouse account can read those values.
          </p>

          <h2>Retention and Deletion</h2>
          <p>
            On your own server, everything (transcripts, search index, backups) lives where you put
            it, and none of it reaches us. The rest of this section is about the hosted service.
          </p>
          <p>
            We keep your transcripts until you delete them, close your account, or your
            workspace's subscription ends and its 30-day retention window passes. A running
            workspace does not expire sessions on a timer, and we don't thin old history to save
            space.
          </p>
          <p>
            You can delete your account in Settings, on the Your data page. It deletes every
            session now: the catalog rows, the search index and its embeddings, the stored
            transcript bytes, images, and the older archive copy of each transcript. It then
            re-reads each store and reports it empty or names what is still there. This is a real
            delete, not a flag that hides the session. Deleting a single session works the same way:
            open it and choose Delete session in the session actions menu.
          </p>
          <p>
            Backups are the honest exception. We back the hosted database up off-site, encrypted,
            and a snapshot taken before you deleted something still holds it until that snapshot
            ages out: recent copies for two days, daily copies for two weeks, eight weekly copies,
            twelve monthly copies, and two annual copies. Deleted data can remain in those
            encrypted backups for up to two years. We never restore deleted data back into the service.
          </p>
          <p>
            So deleting a session is not the same as un-leaking a secret. If a transcript ever
            held a live key, token, or password, rotate it. Rotation is the only thing that
            actually revokes it.
          </p>

          <h2>Your Controls</h2>
          <p>You have control over your data:</p>
          <ul>
            <li><strong>View</strong> - See your sessions and timeline data</li>
            <li><strong>Revoke</strong> - Revoke a machine's device tokens in Settings &rarr; Devices</li>
            <li><strong>Export</strong> - Download a zip of all your sessions in Settings &rarr; Your data. Only you can download it, and it is deleted after 24 hours</li>
            <li><strong>Delete</strong> - Delete your whole account in Settings &rarr; Your data. For a single session, open it and choose Delete session in the session actions menu</li>
          </ul>

          <h2>Responsible Disclosure</h2>
          <p>
            If you discover a security vulnerability, please report it to us:
          </p>
          <ul>
            <li>Email: <a href="mailto:support@longhouse.ai">support@longhouse.ai</a></li>
            <li>Include details and steps to reproduce</li>
            <li>Allow reasonable time for us to address it</li>
          </ul>

          <div className="security-contact">
            <h3>Questions?</h3>
            <p>
              For security questions, join our <a href="https://discord.gg/mekG4Pp5q" target="_blank" rel="noopener noreferrer">Discord</a> or
              email <a href="mailto:support@longhouse.ai">support@longhouse.ai</a>
            </p>
            <p>
              For privacy questions, see our <a href={PRIVACY_URL}>Privacy Policy</a>. The hosted
              service is covered by our <a href={TERMS_URL}>Terms of Service</a>.
            </p>
          </div>
        </div>
      </main>

      <footer className="info-page-footer">
        <p>&copy; {currentYear} Longhouse. All rights reserved.</p>
      </footer>
    </div>
  );
}
