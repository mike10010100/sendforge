import { render } from 'preact';
import { App } from './ui/App.js';
import './ui/styles.css';

/**
 * Registers the Sendforge Service Worker for offline PWA caching.
 * Only attempts registration on HTTPS, localhost, or 127.0.0.1.
 */
export function registerServiceWorker(): Promise<ServiceWorkerRegistration | null> {
  if (
    typeof window !== 'undefined' &&
    'serviceWorker' in navigator &&
    (window.location.protocol === 'https:' ||
      window.location.hostname === 'localhost' ||
      window.location.hostname === '127.0.0.1')
  ) {
    return navigator.serviceWorker
      .register('/sw.js', { scope: '/' })
      .then((reg) => {
        return reg;
      })
      .catch(() => {
        // Graceful non-blocking fallback in unsupported/restricted environments
        return null;
      });
  }
  return Promise.resolve(null);
}

const container = document.getElementById('app');
if (container) {
  const baseUrlAttr =
    document.querySelector('meta[name="sendforge-base-url"]')?.getAttribute('content')?.trim();
  // Default to '.' (current directory) so nested multi-repo paths (/owner/repo/) fetch
  // relative ./meta.json and ./objects/* instead of root-absolute /meta.json.
  const baseUrlMeta = baseUrlAttr && baseUrlAttr.length > 0 ? baseUrlAttr : '.';
  const initialRouteMeta =
    document.querySelector('meta[name="sendforge-initial-route"]')?.getAttribute('content')?.trim();
  if (initialRouteMeta && !window.location.hash) {
    window.history.replaceState(null, '', initialRouteMeta);
  }
  // Clear pre-rendered zero-JS HTML fallback cleanly before mounting interactive SPA
  container.replaceChildren();
  render(<App baseUrl={baseUrlMeta} />, container);
  void registerServiceWorker();
}
