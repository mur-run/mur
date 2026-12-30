import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { LanguageProvider } from "./i18n";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { installImeGuard } from "./imeGuard";
import { applyTheme, getStoredTheme } from "./theme";
import "./styles/index.css";

installImeGuard();

// Pet windows are transparent; the themed body background would otherwise
// paint them as an opaque square. Tag before the first render to avoid a flash.
if (window.location.hash.startsWith("#/pet/")) {
  document.body.classList.add("pet-window");
}

// Apply the saved theme before first render to avoid a flash of the wrong palette.
applyTheme(getStoredTheme());
// The pop-out chat is a dark glass window in both themes (chat-window.css), so
// it takes the dark tokens; light ones are unreadable on it.
if (window.location.hash.startsWith("#/chat/")) {
  document.documentElement.setAttribute("data-theme", "dark");
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <ErrorBoundary>
      <LanguageProvider>
        <App />
      </LanguageProvider>
    </ErrorBoundary>
  </React.StrictMode>,
);
