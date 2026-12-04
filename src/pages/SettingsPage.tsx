// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import { ChangeEvent, FormEvent, memo, useCallback, useEffect, useRef, useState } from "react";
import { clsx } from "clsx";
import { formatSpeed } from "../lib/format";
import { orangeApi } from "../lib/tauri";
import { applyTheme, THEMES } from "../lib/themes";
import type { AppSettings, UpdateCheckResult } from "../lib/types";
import { VIDEO_QUALITY_OPTIONS } from "../lib/types";

interface SettingsPageProps {
  settings: AppSettings;
  onSave: (settings: AppSettings) => Promise<void>;
  onCleanupHistory: () => void;
}

function mbps(value: number | null): string {
  return value ? String(value / 1024 / 1024) : "";
}

function parseMbps(value: string): number | null {
  const numeric = Number(value);
  if (!value.trim()) return null;
  if (!Number.isFinite(numeric) || numeric <= 0) {
    throw new Error("Speed limits must be positive numbers, or blank for unlimited.");
  }
  return Math.round(numeric * 1024 * 1024);
}

function minutesToTime(value: number | null | undefined): string {
  if (value == null) return "";
  return `${String(Math.floor(value / 60)).padStart(2, "0")}:${String(value % 60).padStart(2, "0")}`;
}

function timeToMinutes(value: string, label: string): number | null {
  if (!value) return null;
  const [hours, minutes] = value.split(":").map(Number);
  if (!Number.isInteger(hours) || !Number.isInteger(minutes) || hours > 23 || minutes > 59) {
    throw new Error(`${label} must be a valid time.`);
  }
  return hours * 60 + minutes;
}

function parsePositiveInt(value: string, label: string): number | null {
  if (!value.trim()) return null;
  const numeric = Number(value);
  if (!Number.isInteger(numeric) || numeric < 1 || (label === "Concurrent downloads" && numeric > 32)) {
    throw new Error(label === "Concurrent downloads" ? "Concurrent downloads must be between 1 and 32." : `${label} must be a positive integer.`);
  }
  return numeric;
}

function exportSettings(settings: AppSettings) {
  const blob = new Blob([JSON.stringify(settings, null, 2)], { type: "application/json" });
  const href = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = href;
  link.download = "orangedl-settings.json";
  link.click();
  window.setTimeout(() => URL.revokeObjectURL(href), 0);
}

export const SettingsPage = memo(function SettingsPage({ settings, onSave, onCleanupHistory }: SettingsPageProps) {
  // --- State -----------------------------------------------------------------

  const [directory, setDirectory] = useState(settings.defaultDownloadDirectory);
  const [defaultSpeedLimit, setDefaultSpeedLimit] = useState(mbps(settings.defaultSpeedLimitBps));
  const [globalSpeedLimit, setGlobalSpeedLimit] = useState(mbps(settings.globalSpeedLimitBps));
  const [proxyUrl, setProxyUrl] = useState(settings.proxyUrl ?? "");
  const [maxConcurrent, setMaxConcurrent] = useState(String(settings.maxConcurrentDownloads));
  const [segmentConnections, setSegmentConnections] = useState(String(settings.segmentConnections ?? 32));
  const [defaultMaxRetries, setDefaultMaxRetries] = useState(String(settings.defaultMaxRetries ?? 3));
  const [downloadScheduleEnabled, setDownloadScheduleEnabled] = useState(
    settings.downloadScheduleEnabled ?? false,
  );
  const [downloadScheduleStart, setDownloadScheduleStart] = useState(
    minutesToTime(settings.downloadScheduleStartMinute),
  );
  const [downloadScheduleEnd, setDownloadScheduleEnd] = useState(
    minutesToTime(settings.downloadScheduleEndMinute),
  );
  const [closeToTray, setCloseToTray] = useState(settings.closeToTray ?? true);
  const [notificationsEnabled, setNotificationsEnabled] = useState(
    settings.notificationsEnabled ?? true,
  );
  const [notificationSound, setNotificationSound] = useState(settings.notificationSound ?? false);
  const [backgroundUpdateNotifications, setBackgroundUpdateNotifications] = useState(
    settings.backgroundUpdateNotifications ?? false,
  );
  const [autoOpenFolder, setAutoOpenFolder] = useState(
    settings.autoOpenFolderOnCompletion ?? false,
  );
  const [categorizeDownloads, setCategorizeDownloads] = useState(
    settings.categorizeDownloadsByType ?? false,
  );
  const [autoResumeInterrupted, setAutoResumeInterrupted] = useState(
    settings.autoResumeInterruptedDownloads ?? false,
  );
  const [historyRetentionDays, setHistoryRetentionDays] = useState(
    settings.historyRetentionDays ? String(settings.historyRetentionDays) : "",
  );
  const [historyMaxRows, setHistoryMaxRows] = useState(
    settings.historyMaxRows ? String(settings.historyMaxRows) : "",
  );
  const [defaultVideoQuality, setDefaultVideoQuality] = useState(
    settings.defaultVideoQuality ?? "best",
  );
  const [theme, setTheme] = useState(settings.theme);
  const [saving, setSaving] = useState(false);
  const [checkingUpdates, setCheckingUpdates] = useState(false);
  const [updateResult, setUpdateResult] = useState<UpdateCheckResult | null>(null);
  const [error, setError] = useState("");
  const importInputRef = useRef<HTMLInputElement>(null);

  // --- Handlers --------------------------------------------------------------

  const handlePickDirectory = useCallback(async () => {
    try {
      const picked = await orangeApi.pickDirectory();
      if (picked) setDirectory(picked);
    } catch {
      // user cancelled or not supported
    }
  }, []);

  useEffect(() => {
    setDirectory(settings.defaultDownloadDirectory);
    setDefaultSpeedLimit(mbps(settings.defaultSpeedLimitBps));
    setGlobalSpeedLimit(mbps(settings.globalSpeedLimitBps));
    setProxyUrl(settings.proxyUrl ?? "");
    setMaxConcurrent(String(settings.maxConcurrentDownloads));
    setSegmentConnections(String(settings.segmentConnections ?? 32));
    setDefaultMaxRetries(String(settings.defaultMaxRetries ?? 3));
    setDownloadScheduleEnabled(settings.downloadScheduleEnabled ?? false);
    setDownloadScheduleStart(minutesToTime(settings.downloadScheduleStartMinute));
    setDownloadScheduleEnd(minutesToTime(settings.downloadScheduleEndMinute));
    setCloseToTray(settings.closeToTray ?? true);
    setNotificationsEnabled(settings.notificationsEnabled ?? true);
    setNotificationSound(settings.notificationSound ?? false);
    setBackgroundUpdateNotifications(settings.backgroundUpdateNotifications ?? false);
    setAutoOpenFolder(settings.autoOpenFolderOnCompletion ?? false);
    setCategorizeDownloads(settings.categorizeDownloadsByType ?? false);
    setAutoResumeInterrupted(settings.autoResumeInterruptedDownloads ?? false);
    setHistoryRetentionDays(settings.historyRetentionDays ? String(settings.historyRetentionDays) : "");
    setHistoryMaxRows(settings.historyMaxRows ? String(settings.historyMaxRows) : "");
    setDefaultVideoQuality(settings.defaultVideoQuality ?? "best");
    setTheme(settings.theme);
  }, [
    settings.defaultDownloadDirectory,
    settings.defaultSpeedLimitBps,
    settings.globalSpeedLimitBps,
    settings.closeToTray,
    settings.notificationsEnabled,
    settings.notificationSound,
    settings.backgroundUpdateNotifications,
    settings.autoOpenFolderOnCompletion,
    settings.historyRetentionDays,
    settings.historyMaxRows,
    settings.theme,
  ]);

  async function handleThemeSelect(id: string) {
    setTheme(id);
    applyTheme(id);
    await onSave({ ...settings, theme: id });
  }

  function buildRequest(firstRunCompleted = settings.firstRunCompleted): AppSettings {
    return {
      defaultDownloadDirectory: directory.trim(),
      defaultSpeedLimitBps: parseMbps(defaultSpeedLimit),
      globalSpeedLimitBps: parseMbps(globalSpeedLimit),
      proxyUrl: proxyUrl.trim() || null,
      maxConcurrentDownloads: parsePositiveInt(maxConcurrent, "Concurrent downloads") ?? 3,
      segmentConnections: parsePositiveInt(segmentConnections, "Segment connections") ?? 32,
      defaultMaxRetries: parsePositiveInt(defaultMaxRetries, "Default retry count") ?? 3,
      autoResumeInterruptedDownloads: autoResumeInterrupted,
      downloadScheduleEnabled,
      downloadScheduleStartMinute: timeToMinutes(downloadScheduleStart, "Schedule start"),
      downloadScheduleEndMinute: timeToMinutes(downloadScheduleEnd, "Schedule end"),
      closeToTray,
      notificationsEnabled,
      notificationSound,
      backgroundUpdateNotifications,
      autoOpenFolderOnCompletion: autoOpenFolder,
      categorizeDownloadsByType: categorizeDownloads,
      historyRetentionDays: parsePositiveInt(historyRetentionDays, "History retention days"),
      historyMaxRows: parsePositiveInt(historyMaxRows, "History max rows"),
      firstRunCompleted,
      theme,
      defaultVideoQuality,
    };
  }

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setError("");

    setSaving(true);
    try {
      if (downloadScheduleEnabled && (!downloadScheduleStart || !downloadScheduleEnd)) {
        throw new Error("Choose both schedule start and end times.");
      }
      await onSave(buildRequest());
    } catch (saveError) {
      setError(String(saveError));
    } finally {
      setSaving(false);
    }
  }

  async function handleImportSettings(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0];
    event.target.value = "";
    if (!file) return;

    setError("");
    try {
      const parsed = JSON.parse(await file.text()) as Partial<AppSettings>;
      await onSave({
        defaultDownloadDirectory: parsed.defaultDownloadDirectory ?? settings.defaultDownloadDirectory,
        defaultSpeedLimitBps: parsed.defaultSpeedLimitBps ?? null,
        globalSpeedLimitBps: parsed.globalSpeedLimitBps ?? null,
        proxyUrl: parsed.proxyUrl ?? null,
        maxConcurrentDownloads: parsed.maxConcurrentDownloads ?? settings.maxConcurrentDownloads,
        segmentConnections: parsed.segmentConnections ?? settings.segmentConnections,
        defaultMaxRetries: parsed.defaultMaxRetries ?? settings.defaultMaxRetries,
        autoResumeInterruptedDownloads: parsed.autoResumeInterruptedDownloads ?? settings.autoResumeInterruptedDownloads,
        downloadScheduleEnabled: parsed.downloadScheduleEnabled ?? settings.downloadScheduleEnabled,
        downloadScheduleStartMinute:
          parsed.downloadScheduleStartMinute ?? settings.downloadScheduleStartMinute,
        downloadScheduleEndMinute:
          parsed.downloadScheduleEndMinute ?? settings.downloadScheduleEndMinute,
        closeToTray: parsed.closeToTray ?? settings.closeToTray,
        notificationsEnabled: parsed.notificationsEnabled ?? settings.notificationsEnabled,
        notificationSound: parsed.notificationSound ?? settings.notificationSound,
        backgroundUpdateNotifications:
          parsed.backgroundUpdateNotifications ?? settings.backgroundUpdateNotifications,
        autoOpenFolderOnCompletion:
          parsed.autoOpenFolderOnCompletion ?? settings.autoOpenFolderOnCompletion,
        categorizeDownloadsByType:
          parsed.categorizeDownloadsByType ?? settings.categorizeDownloadsByType,
        historyRetentionDays: parsed.historyRetentionDays ?? null,
        historyMaxRows: parsed.historyMaxRows ?? null,
        firstRunCompleted: parsed.firstRunCompleted ?? settings.firstRunCompleted,
        theme: parsed.theme ?? settings.theme,
        defaultVideoQuality: parsed.defaultVideoQuality ?? settings.defaultVideoQuality,
      });
    } catch (importError) {
      setError(`Settings import failed: ${String(importError)}`);
    }
  }

  async function checkForUpdates() {
    setCheckingUpdates(true);
    setUpdateResult(null);
    setError("");
    try {
      setUpdateResult(await orangeApi.checkForUpdates());
    } catch (updateError) {
      setError(String(updateError));
    } finally {
      setCheckingUpdates(false);
    }
  }

  function resetDefaults() {
    if (!window.confirm("Reset download, notification, and history settings?")) return;
    setDirectory("");
    setDefaultSpeedLimit("");
    setGlobalSpeedLimit("");
    setProxyUrl("");
    setMaxConcurrent("3");
    setDefaultMaxRetries("3");
    setAutoResumeInterrupted(false);
    setCategorizeDownloads(false);
    setDownloadScheduleEnabled(false);
    setDownloadScheduleStart("");
    setDownloadScheduleEnd("");
    setCloseToTray(true);
    setNotificationsEnabled(true);
    setNotificationSound(false);
    setBackgroundUpdateNotifications(false);
    setAutoOpenFolder(false);
    setSegmentConnections("32");
    setHistoryRetentionDays("");
    setHistoryMaxRows("");
    setDefaultVideoQuality("best");
  }

  // --- Render ----------------------------------------------------------------

  return (
    <div className="settings-page">
      <div className="settings-header">
        <div>
          <p className="page-eyebrow">Preferences</p>
          <h2 className="page-title">Download settings</h2>
        </div>
        <span className="settings-badge">Saved locally</span>
      </div>

      <form onSubmit={handleSubmit} className="settings-card">
        <section className="settings-group">
          <div className="settings-section-title">
            <span className="settings-section-mark">TH</span>
            <div>
              <h3>Appearance</h3>
              <p>Pick a theme — it applies instantly and is saved right away.</p>
            </div>
          </div>

          <div className="theme-grid" role="radiogroup" aria-label="Color theme">
            {THEMES.map((option) => (
              <button
                key={option.id}
                type="button"
                role="radio"
                aria-checked={theme === option.id}
                className={clsx("theme-option", theme === option.id && "active")}
                onClick={() => void handleThemeSelect(option.id)}
              >
                <span className="theme-swatch" aria-hidden="true">
                  {option.swatch.map((color, index) => (
                    <i key={index} style={{ background: color }} />
                  ))}
                </span>
                <span className="theme-name">
                  {option.label}
                  {theme === option.id ? <span className="theme-active-tag">Active</span> : null}
                </span>
                <span className="theme-desc">{option.description}</span>
              </button>
            ))}
          </div>
        </section>

        <section className="settings-group">
          <div className="settings-section-title">
            <span className="settings-section-mark">DL</span>
            <div>
              <h3>Downloads</h3>
              <p>Defaults used when new transfers leave fields blank.</p>
            </div>
          </div>

          <div className="settings-field">
            <span>Default directory</span>
            <div className="settings-inline">
              <input
                value={directory}
                onChange={(event) => setDirectory(event.target.value)}
                placeholder="Use system Downloads folder"
              />
              <button type="button" onClick={handlePickDirectory} className="secondary-button">
                Browse
              </button>
            </div>
            <small>The folder is created on save if it does not already exist.</small>
          </div>

          <label className="settings-field">
            <span>Connections per segmented download</span>
            <input
              value={segmentConnections}
              onChange={(event) => setSegmentConnections(event.target.value)}
              inputMode="numeric"
              placeholder="32"
            />
            <small>1–64 connections, shared per server across active downloads; higher values help high-latency servers but use more network and memory.</small>
          </label>

          <label className="settings-field">
            <span>Default video quality</span>
            <select
              value={defaultVideoQuality}
              onChange={(event) => setDefaultVideoQuality(event.target.value)}
            >
              {VIDEO_QUALITY_OPTIONS.map((option) => (
                <option key={option.value} value={option.value}>
                  {option.label}
                </option>
              ))}
            </select>
            <small>Used as the initial quality when adding a video download.</small>
          </label>

          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={autoOpenFolder}
              onChange={(event) => setAutoOpenFolder(event.target.checked)}
            />
            <span>Open containing folder when a download completes</span>
          </label>

          <label className="settings-field">
            <span>Default retry count</span>
            <input
              value={defaultMaxRetries}
              onChange={(event) => setDefaultMaxRetries(event.target.value)}
              inputMode="numeric"
              placeholder="3"
            />
          </label>

          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={downloadScheduleEnabled}
              onChange={(event) => setDownloadScheduleEnabled(event.target.checked)}
            />
            <span>Only start queued downloads inside a daily time window</span>
          </label>

          {downloadScheduleEnabled && (
            <div className="settings-inline">
              <label className="settings-field">
                <span>Start time</span>
                <input type="time" value={downloadScheduleStart} onChange={(event) => setDownloadScheduleStart(event.target.value)} />
              </label>
              <label className="settings-field">
                <span>End time</span>
                <input type="time" value={downloadScheduleEnd} onChange={(event) => setDownloadScheduleEnd(event.target.value)} />
              </label>
            </div>
          )}

          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={autoResumeInterrupted}
              onChange={(event) => setAutoResumeInterrupted(event.target.checked)}
            />
            <span>Resume interrupted downloads when OrangeDL starts</span>
          </label>

          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={closeToTray}
              onChange={(event) => setCloseToTray(event.target.checked)}
            />
            <span>Close to tray</span>
          </label>
          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={categorizeDownloads}
              onChange={(event) => setCategorizeDownloads(event.target.checked)}
            />
            <span>Sort new downloads into file-type folders</span>
          </label>
        </section>

        <section className="settings-group">
          <div className="settings-section-title">
            <span className="settings-section-mark">SP</span>
            <div>
              <h3>Speed</h3>
              <p>Caps are stored in megabytes per second.</p>
            </div>
          </div>

          <label className="settings-field">
            <span>HTTP/HTTPS proxy</span>
            <input
              value={proxyUrl}
              onChange={(event) => setProxyUrl(event.target.value)}
              placeholder="http://127.0.0.1:8080"
              spellCheck={false}
            />
            <small>Applies to newly started transfers; embedded proxy credentials are not stored.</small>
          </label>

          <label className="settings-field">
            <span>Default speed limit MiB/s</span>
            <input
              value={defaultSpeedLimit}
              onChange={(event) => setDefaultSpeedLimit(event.target.value)}
              inputMode="decimal"
              placeholder="Unlimited"
            />
            <small>
              Current:{" "}
              {settings.defaultSpeedLimitBps
                ? formatSpeed(settings.defaultSpeedLimitBps)
                : "Unlimited"}
            </small>
          </label>

          <label className="settings-field">
            <span>Global speed limit MiB/s</span>
            <input
              value={globalSpeedLimit}
              onChange={(event) => setGlobalSpeedLimit(event.target.value)}
              inputMode="decimal"
              placeholder="Unlimited"
            />
          </label>

          <label className="settings-field">
            <span>Concurrent downloads</span>
            <input
              value={maxConcurrent}
              onChange={(event) => setMaxConcurrent(event.target.value)}
              inputMode="numeric"
              placeholder="3"
            />
            <small>Queue slots that can run at once, from 1 to 32.</small>
          </label>
        </section>

        <section className="settings-group">
          <div className="settings-section-title">
            <span className="settings-section-mark">NT</span>
            <div>
              <h3>Notifications</h3>
              <p>Completion and failure alerts.</p>
            </div>
          </div>

          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={notificationsEnabled}
              onChange={(event) => setNotificationsEnabled(event.target.checked)}
            />
            <span>Show native notifications</span>
          </label>

          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={notificationSound}
              onChange={(event) => setNotificationSound(event.target.checked)}
            />
            <span>Allow notification sound when supported</span>
          </label>
        </section>

        <section className="settings-group">
          <div className="settings-section-title">
            <span className="settings-section-mark">UP</span>
            <div>
              <h3>Installer/update</h3>
              <p>Update checks never install without confirmation.</p>
            </div>
          </div>

          <label className="settings-field settings-field--checkbox">
            <input
              type="checkbox"
              checked={backgroundUpdateNotifications}
              onChange={(event) => setBackgroundUpdateNotifications(event.target.checked)}
            />
            <span>Notify when a newer release is found</span>
          </label>

          <div className="settings-inline settings-inline--wrap">
            <button
              type="button"
              className="secondary-button"
              onClick={checkForUpdates}
              disabled={checkingUpdates}
            >
              {checkingUpdates ? "Checking" : "Check for updates"}
            </button>
            {updateResult ? (
              <span className="settings-result">
                {updateResult.latestVersion
                  ? `${updateResult.message} Latest: ${updateResult.latestVersion}`
                  : updateResult.message}
              </span>
            ) : null}
          </div>
        </section>

        <section className="settings-group">
          <div className="settings-section-title">
            <span className="settings-section-mark">AD</span>
            <div>
              <h3>Advanced</h3>
              <p>Settings files, cleanup policies, and project documents.</p>
            </div>
          </div>

          <div className="settings-grid-two">
            <label className="settings-field">
              <span>History retention days</span>
              <input
                value={historyRetentionDays}
                onChange={(event) => setHistoryRetentionDays(event.target.value)}
                inputMode="numeric"
                placeholder="Keep forever"
              />
            </label>

            <label className="settings-field">
              <span>History max rows</span>
              <input
                value={historyMaxRows}
                onChange={(event) => setHistoryMaxRows(event.target.value)}
                inputMode="numeric"
                placeholder="No cap"
              />
            </label>
          </div>

          <input
            ref={importInputRef}
            type="file"
            accept="application/json,.json"
            className="sr-only"
            onChange={handleImportSettings}
          />

          <div className="settings-inline settings-inline--wrap">
            <button
              type="button"
              className="secondary-button"
              onClick={() => exportSettings(settings)}
            >
              Export settings
            </button>
            <button
              type="button"
              className="secondary-button"
              onClick={() => importInputRef.current?.click()}
            >
              Import settings
            </button>
            <button type="button" className="secondary-button" onClick={onCleanupHistory}>
              Run cleanup
            </button>
            <a href="https://github.com/misplacedorange/OrangeDL/blob/main/docs/privacy-policy.md" target="_blank" rel="noopener noreferrer">
              Privacy
            </a>
            <a href="https://github.com/misplacedorange/OrangeDL/blob/main/docs/terms-and-conditions.md" target="_blank" rel="noopener noreferrer">
              Terms
            </a>
          </div>
        </section>

        {error ? <div className="settings-error">{error}</div> : null}

        <div className="settings-actions">
          <button type="button" onClick={resetDefaults} className="secondary-button">
            Reset defaults
          </button>
          <button type="submit" disabled={saving} className="primary-button">
            {saving ? "Saving" : "Save settings"}
          </button>
        </div>
      </form>
    </div>
  );
});
