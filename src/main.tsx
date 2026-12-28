import React, { type ComponentType } from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import Preview from "./Preview";
import SettingsPage from "./SettingsPage";
import Popover from "./Popover";
import WidgetPicker from "./WidgetPicker";

// One bundle serves every window; the URL says which one this is.
const VIEWS: Record<string, ComponentType> = {
  preview: Preview,
  settings: SettingsPage,
  popover: Popover,
  widgets: WidgetPicker,
};
const view = new URLSearchParams(window.location.search).get("view") ?? "";
const Root = VIEWS[view] ?? App;

// No browser menu (Back, Refresh...) on a right-click, except where it helps: Cut, Copy
// and Paste in text boxes and on selected text.
document.addEventListener("contextmenu", (e) => {
  const inText = (e.target as Element | null)?.closest?.("input, textarea, [contenteditable]");
  if (!inText && !window.getSelection()?.toString()) e.preventDefault();
});

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <Root />
  </React.StrictMode>,
);
