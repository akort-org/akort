import { StrictMode } from "react";
import { createRoot, hydrateRoot } from "react-dom/client";
import "./tokens.css";
import "./styles/primitives.css";
import "./styles/shell.css";
import "./styles/hero.css";
import "./styles/economics.css";
import "./styles/bento.css";
import "./styles/install.css";
import "./styles/design.css";
import "./styles/docs.css";
import { App } from "./App";
import { loadPageContent } from "./docs/content";
import { matchRoute } from "./routes";

async function start(rootElement: HTMLElement) {
  const route = matchRoute(window.location.pathname) ?? "/";
  // The prerendered page is already on screen; hydration waits for the text it was made from.
  await loadPageContent(route);
  const tree = (
    <StrictMode>
      <App initialRoute={route} />
    </StrictMode>
  );
  if (rootElement.hasChildNodes() && rootElement.innerHTML.trim() !== "<!--app-html-->") {
    hydrateRoot(rootElement, tree);
  } else {
    createRoot(rootElement).render(tree);
  }
}

const rootElement = document.getElementById("root");
if (rootElement) void start(rootElement);
