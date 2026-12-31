import React from "react";
import ReactDOM from "react-dom/client";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import App from "./App";
import { HistoryView } from "./components/HistoryView";
import { SettingsView } from "./components/SettingsView";

let windowLabel = "main";
try {
  windowLabel = getCurrentWebviewWindow().label;
} catch {
  windowLabel = "main";
}

function renderWindow() {
  if (windowLabel === "history") return <HistoryView />;
  if (windowLabel === "settings") return <SettingsView />;
  return <App />;
}

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>{renderWindow()}</React.StrictMode>,
);
