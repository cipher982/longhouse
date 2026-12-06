import React from 'react';

interface ServiceUnavailableProps {
  retryCount: number;
  onRetry: () => void;
}

/**
 * Friendly overlay shown when the backend service is unavailable.
 * This replaces error messages during deployment/restart scenarios.
 */
export function ServiceUnavailable({ retryCount, onRetry }: ServiceUnavailableProps) {
  const isFirstAttempt = retryCount <= 1;

  return (
    <div
      style={{
        position: 'fixed',
        top: 0,
        left: 0,
        right: 0,
        bottom: 0,
        background: 'linear-gradient(135deg, #120B09 0%, #1A1410 100%)',
        display: 'flex',
        alignItems: 'center',
        justifyContent: 'center',
        zIndex: 9999,
      }}
    >
      <div
        style={{
          textAlign: 'center',
          padding: '3rem',
          maxWidth: '400px',
        }}
      >
        {/* Pulsing dot indicator */}
        <div
          style={{
            marginBottom: '1.5rem',
            display: 'flex',
            justifyContent: 'center',
            gap: '8px',
          }}
        >
          {[0, 1, 2].map((i) => (
            <div
              key={i}
              style={{
                width: '12px',
                height: '12px',
                borderRadius: '50%',
                background: '#5D9B4A',
                animation: 'pulse 1.4s ease-in-out infinite',
                animationDelay: `${i * 0.2}s`,
              }}
            />
          ))}
        </div>

        <h2
          style={{
            color: '#F3EAD9',
            fontSize: '1.5rem',
            fontWeight: 600,
            marginBottom: '0.75rem',
            fontFamily: "'Inter', -apple-system, BlinkMacSystemFont, sans-serif",
          }}
        >
          {isFirstAttempt ? 'Connecting to server...' : 'Reconnecting...'}
        </h2>

        <p
          style={{
            color: 'rgba(243, 234, 217, 0.7)',
            fontSize: '1rem',
            lineHeight: 1.6,
            marginBottom: '1.5rem',
            fontFamily: "'Inter', -apple-system, BlinkMacSystemFont, sans-serif",
          }}
        >
          {isFirstAttempt
            ? 'The server is starting up. This usually takes a few seconds.'
            : `Still connecting... (attempt ${retryCount})`}
        </p>

        {retryCount > 3 && (
          <button
            onClick={onRetry}
            style={{
              background: 'rgba(243, 234, 217, 0.1)',
              border: '1px solid rgba(243, 234, 217, 0.2)',
              color: '#F3EAD9',
              padding: '0.75rem 1.5rem',
              borderRadius: '8px',
              fontSize: '0.875rem',
              fontWeight: 500,
              cursor: 'pointer',
              transition: 'all 0.2s ease',
              fontFamily: "'Inter', -apple-system, BlinkMacSystemFont, sans-serif",
            }}
            onMouseOver={(e) => {
              e.currentTarget.style.background = 'rgba(243, 234, 217, 0.15)';
            }}
            onMouseOut={(e) => {
              e.currentTarget.style.background = 'rgba(243, 234, 217, 0.1)';
            }}
          >
            Retry Now
          </button>
        )}

        {/* Pulse animation styles */}
        <style>{`
          @keyframes pulse {
            0%, 100% { opacity: 0.4; transform: scale(0.8); }
            50% { opacity: 1; transform: scale(1); }
          }
        `}</style>
      </div>
    </div>
  );
}

/**
 * Thin strip over the running app while Longhouse restarts. Someone signed in
 * keeps their page; the full-screen ServiceUnavailable is for a first load
 * that has nothing to show.
 */
export function ReconnectingBanner({ onRetry }: { onRetry: () => void }) {
  return (
    <div
      role="status"
      data-testid="service-reconnecting"
      style={{
        position: 'fixed',
        top: 0,
        left: 0,
        right: 0,
        zIndex: 9000,
        display: 'flex',
        justifyContent: 'center',
        alignItems: 'center',
        gap: '12px',
        padding: '6px 12px',
        fontSize: '13px',
        background: '#2A2118',
        color: 'rgba(243, 234, 217, 0.9)',
        borderBottom: '1px solid rgba(243, 234, 217, 0.15)',
      }}
    >
      <span>Longhouse is restarting. What you were looking at stays here while it reconnects.</span>
      <button
        type="button"
        onClick={onRetry}
        style={{ background: 'none', border: 'none', color: '#8FC47A', cursor: 'pointer', textDecoration: 'underline', padding: 0, font: 'inherit' }}
      >
        Check now
      </button>
    </div>
  );
}
