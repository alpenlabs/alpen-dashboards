import { useState } from 'react';
import { Link, useLocation } from 'react-router';
import Bridge from './Bridge';

const bridgePaths = ['/', '/bridge'];

const externalNavLinks = [
  { label: 'Home', href: 'https://alpen.org/' },
  { label: 'Documentation', href: 'https://docs.alpen.org/' },
  { label: 'Blog', href: 'https://alpenlabs.io/blog' },
];

export default function Dashboard() {
  const [isMenuOpen, setMenuOpen] = useState(false);
  const toggleMenu = () => {
    setMenuOpen(prev => !prev);
  };
  const { pathname } = useLocation(); // Get current URL path
  const isBridgePage = bridgePaths.includes(pathname);

  return (
    <div className="dashboard">
      <div className="sidebar">
        {/* Logo Wrapper */}
        <a href="/" className="logo-wrapper">
          <div className="logo-svg">
            <img src="/alpen-logo.svg" alt="ALPEN" />
          </div>
        </a>
        {/* Hamburger / Cross toggle — only shown on mobile */}
        <div className="menu-button" onClick={toggleMenu}>
          {isMenuOpen ? (
            <div className="cross">
              <div className="cross-bar"></div>
              <div className="cross-bar"></div>
            </div>
          ) : (
            <div className="hamburger">
              <div className="hamburger-bar"></div>
              <div className="hamburger-bar"></div>
              <div className="hamburger-bar"></div>
            </div>
          )}
        </div>

        {/* Responsive menu dropdown (mobile) */}
        <nav
          className={`navbar-menu-wrapper ${isMenuOpen ? 'show-menu' : ''}`}
          aria-label="Dashboard navigation"
        >
          <div className="primary-nav-links">
            <Link
              to="/"
              className={`menu-item ${isBridgePage ? 'active' : ''}`}
              onClick={() => setMenuOpen(false)}
            >
              Bridge
            </Link>
          </div>

          <div className="external-nav-links">
            {externalNavLinks.map(link => (
              <a
                key={link.href}
                href={link.href}
                className="menu-item"
                target="_blank"
                rel="noopener noreferrer"
                onClick={() => setMenuOpen(false)}
              >
                {link.label}
              </a>
            ))}
          </div>
        </nav>
      </div>

      <div className="content">
        {/* Bridge Page Content */}
        {isBridgePage && (
          <div className="bridge-content">
            <Bridge></Bridge>
          </div>
        )}
      </div>
    </div>
  );
}
