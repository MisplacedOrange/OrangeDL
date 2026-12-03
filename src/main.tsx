// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { applyStoredTheme } from "./lib/themes";
import "./index.css";
import "./styles/theme.css";
import "./styles/utilities.css";
import "./styles/layout.css";
import "./styles/downloads.css";
import "./styles/settings.css";
import "./styles/feedback.css";
import "./styles/responsive.css";

applyStoredTheme();

const rootElement = document.getElementById("root");
if (!rootElement) {
  throw new Error("OrangeDL root element is missing");
}

ReactDOM.createRoot(rootElement).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
