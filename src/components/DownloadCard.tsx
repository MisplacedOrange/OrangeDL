// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import { memo, useEffect, useRef, useState } from "react";
import { clsx } from "clsx";
import type { ChecksumResult, Download, UpdateDownloadOptionsRequest } from "../lib/types";
import { formatBytes, formatEta, formatSpeed, progressValue, statusLabel } from "../lib/format";

const TERMINAL_STATUSES: ReadonlySet<Download["status"]> = new Set(["completed", "cancelled", "failed"]);

interface DownloadCardProps {
  download: Download;
  pinned?: boolean;
  queuePosition?: number;
  recoveryActionText?: string | null;
  scheduleBlocked?: boolean;
  onOpenScheduleSettings?: () => void;
  expanded?: boolean;
  selected?: boolean;
  onToggleSelected?: (id: string) => void;
  onTogglePinned?: (id: string) => void;
  onToggleExpanded?: (id: string) => void;
  onDownloadAgain?: (url: string) => void;
  onPause: (id: string) => void;
  onResume: (id: string) => void;
  onPrioritize?: (id: string) => void;
  onCancel: (id: string) => void;
  onDelete: (id: string) => void;
  onUpdateOptions?: (request: UpdateDownloadOptionsRequest) => Promise<void>;
  onVerifyChecksum?: (id: string, expectedSha256?: string | null) => Promise<ChecksumResult>;
  onOpenFile?: (id: string) => void;
  onRevealInExplorer?: (id: string) => void;
  onMove?: (id: string) => void;
  onRename?: (id: string, newName: string) => Promise<void>;
}

function fileKindModifier(fileName: string): string {
  const extension = fileName.split(".").pop()?.toLowerCase() ?? "";
  if (["mp4", "mkv", "avi", "mov", "webm", "m4v"].includes(extension)) return "file-kind--video";
  if (["mp3", "flac", "wav", "ogg", "opus", "m4a", "aac"].includes(extension)) return "file-kind--audio";
  if (["jpg", "jpeg", "png", "gif", "webp", "avif", "bmp", "svg"].includes(extension)) return "file-kind--image";
  if (["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst"].includes(extension)) return "file-kind--archive";
  if (["pdf", "doc", "docx", "txt", "md", "xls", "xlsx", "ppt", "pptx", "csv"].includes(extension)) return "file-kind--document";
  if (["exe", "msi", "dmg", "pkg", "deb", "rpm", "appimage"].includes(extension)) return "file-kind--program";
  return "file-kind--other";
}

export const DownloadCard = memo(function DownloadCard({
  download,
  pinned = false,
  queuePosition,
  recoveryActionText,
  scheduleBlocked = false,
  onOpenScheduleSettings,
  expanded: controlledExpanded,
  selected = false,
  onToggleSelected,
  onTogglePinned,
  onToggleExpanded,
  onDownloadAgain,
  onPause,
  onResume,
  onPrioritize,
  onCancel,
  onDelete,
  onUpdateOptions,
  onVerifyChecksum,
  onOpenFile,
  onRevealInExplorer,
  onMove,
  onRename,
}: DownloadCardProps) {
  const [internalExpanded, setInternalExpanded] = useState(false);
  const expanded = controlledExpanded ?? internalExpanded;
  const [copied, setCopied] = useState(false);
  const [copiedPath, setCopiedPath] = useState(false);
  const [copiedError, setCopiedError] = useState(false);
  const [maxRetriesDraft, setMaxRetriesDraft] = useState(String(download.maxRetries));
  const [speedDraft, setSpeedDraft] = useState(
    download.speedLimitBps ? String(download.speedLimitBps / 1024 / 1024) : "",
  );
  const [checksumDraft, setChecksumDraft] = useState(download.checksumSha256 ?? "");
  const [checksumResult, setChecksumResult] = useState<ChecksumResult | null>(null);
  const [savingOptions, setSavingOptions] = useState(false);
  const [verifying, setVerifying] = useState(false);
  const [showRename, setShowRename] = useState(false);
  const [renameDraft, setRenameDraft] = useState(download.fileName);
  const [renaming, setRenaming] = useState(false);
  const copyTimeoutRef = useRef<number | null>(null);
  const copyErrorTimeoutRef = useRef<number | null>(null);

  useEffect(() => () => {
    if (copyTimeoutRef.current !== null) window.clearTimeout(copyTimeoutRef.current);
    if (copyErrorTimeoutRef.current !== null) window.clearTimeout(copyErrorTimeoutRef.current);
  }, []);

  const progress = progressValue(download);
  const progressPercent = Math.round(progress);
  const statusText = statusLabel(download.status);
  const totalBytesLabel = download.totalBytes ? formatBytes(download.totalBytes) : null;
  const canPause = download.status === "downloading" || download.status === "queued";
  const canResume = download.status === "paused" || download.status === "failed";
  const canCancel = !TERMINAL_STATUSES.has(download.status);
  const canDelete = TERMINAL_STATUSES.has(download.status);
  const canDownloadAgain = TERMINAL_STATUSES.has(download.status);
  const isRunning = download.status === "downloading";
  const isComplete = download.status === "completed";

  useEffect(() => {
    setSpeedDraft(download.speedLimitBps ? String(download.speedLimitBps / 1024 / 1024) : "");
    setMaxRetriesDraft(String(download.maxRetries));
    setChecksumDraft(download.checksumSha256 ?? "");
  }, [download.checksumSha256, download.maxRetries, download.speedLimitBps]);

  function copyUrl() {
    void navigator.clipboard.writeText(download.url).then(() => {
      setCopied(true);
      if (copyTimeoutRef.current !== null) window.clearTimeout(copyTimeoutRef.current);
      copyTimeoutRef.current = window.setTimeout(() => setCopied(false), 1500);
    });
  }

  function copyDestination() {
    void navigator.clipboard.writeText(download.destination).then(() => {
      setCopiedPath(true);
      setTimeout(() => setCopiedPath(false), 1500);
    });
  }

  function copyError() {
    if (!download.error) return;
    void navigator.clipboard.writeText(download.error).then(() => {
      setCopiedError(true);
      if (copyErrorTimeoutRef.current !== null) window.clearTimeout(copyErrorTimeoutRef.current);
      copyErrorTimeoutRef.current = window.setTimeout(() => setCopiedError(false), 1500);
    });
  }

  async function saveOptions() {
    if (!onUpdateOptions) return;
    const numericLimit = Number(speedDraft);
    const clearSpeedLimit = !speedDraft.trim();
    if (!clearSpeedLimit && (!Number.isFinite(numericLimit) || numericLimit <= 0)) return;
    const maxRetries = Number(maxRetriesDraft);
    if (!Number.isInteger(maxRetries) || maxRetries < 1 || maxRetries > 20) return;

    setSavingOptions(true);
    try {
      await onUpdateOptions({
        id: download.id,
        speedLimitBps: clearSpeedLimit ? null : Math.round(numericLimit * 1024 * 1024),
        clearSpeedLimit,
        maxRetries,
      });
    } finally {
      setSavingOptions(false);
    }
  }

  async function doRename() {
    if (!onRename || !renameDraft.trim()) return;
    setRenaming(true);
    try {
      await onRename(download.id, renameDraft.trim());
      setShowRename(false);
    } finally {
      setRenaming(false);
    }
  }

  async function verifyChecksum() {
    if (!onVerifyChecksum) return;
    setVerifying(true);
    try {
      const result = await onVerifyChecksum(download.id, checksumDraft.trim() || null);
      setChecksumResult(result);
    } finally {
      setVerifying(false);
    }
  }

  const etaLabel = download.etaSeconds != null && download.etaSeconds > 0
    ? formatEta(download.etaSeconds)
    : null;

  return (
    <article
      className={clsx(
        "download-row",
        isRunning && "is-active",
        pinned && "is-pinned",
        selected && "is-selected",
        expanded && "is-expanded",
      )}
    >
      {/* Main row — click to expand. A div with button semantics rather than
          a real <button> because the action buttons inside it would otherwise
          be nested interactive elements (invalid HTML). */}
      <div
        role="button"
        tabIndex={0}
        className="download-row-summary"
        onClick={() => {
          if (onToggleExpanded) onToggleExpanded(download.id);
          else setInternalExpanded((v) => !v);
        }}
        onDoubleClick={() => {
          if (isComplete && onOpenFile) onOpenFile(download.id);
        }}
        onKeyDown={(event) => {
          if (event.target !== event.currentTarget) return;
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            if (onToggleExpanded) onToggleExpanded(download.id);
            else setInternalExpanded((v) => !v);
          }
        }}
        aria-expanded={expanded}
        aria-label={`${download.fileName}, ${statusText}, ${progressPercent} percent`}
      >
        <div className="download-name-cell">
          {onToggleSelected ? (
            <input
              type="checkbox"
              className="download-select"
              checked={selected}
              onClick={(event) => event.stopPropagation()}
              onChange={() => onToggleSelected(download.id)}
              aria-label={`Select ${download.fileName}`}
            />
          ) : null}
          <span className={clsx("file-kind", fileKindModifier(download.fileName), isComplete && "is-complete")} />
          <div className="download-name-text">
            <div className="download-title-line">
              <h3 className="download-title truncate">{download.fileName}</h3>
              {onTogglePinned ? (
                <button
                  type="button"
                  className={clsx("pin-download-button", pinned && "is-pinned")}
                  onClick={(event) => {
                    event.stopPropagation();
                    onTogglePinned(download.id);
                  }}
                  aria-label={`${pinned ? "Unpin" : "Pin"} ${download.fileName}`}
                  aria-pressed={pinned}
                  title={pinned ? "Unpin download" : "Pin download"}
                >
                  <span aria-hidden="true">★</span>
                </button>
              ) : null}
            </div>
            {!expanded && download.error ? (
              <p className="download-error">{download.error}</p>
            ) : null}
          </div>
        </div>

        <div className="cell-strong tabular">
          {totalBytesLabel ?? "Unknown"}
        </div>

        <div className="download-status-cell">
          {isComplete ? (
            <span className="cell-muted">Completed</span>
          ) : (
            <>
              <div
                className="row-progress"
                role="progressbar"
                aria-valuenow={progressPercent}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-label={`${download.fileName} progress`}
              >
                <span style={{ width: `${progress}%` }} />
              </div>
              <div className="download-status-copy">
                <span>{statusLabel(download.status)}{download.status === "queued" && queuePosition ? ` · #${queuePosition}` : ""}</span>
                {recoveryActionText ? <span className="download-waiting-copy">{recoveryActionText}</span> : null}
                <span className="tabular">{Math.round(progress)}%</span>
              </div>
            </>
          )}
        </div>

        <div className="cell-strong tabular">
          {isRunning ? formatSpeed(download.speedBps) : "0 B/s"}
        </div>

        <div className="cell-muted">{formatAdded(download.createdAt)}</div>

        <div className="row-actions" onClick={(e) => e.stopPropagation()}>
          {canPause ? (
            <button type="button" className="row-action primary" onClick={() => onPause(download.id)} aria-label={`Pause ${download.fileName}`}>
              Pause
            </button>
          ) : null}
          {canResume ? (
            <button type="button" className="row-action primary" onClick={() => onResume(download.id)} aria-label={`${download.status === "failed" ? "Retry" : "Resume"} ${download.fileName}`}>
              {download.status === "failed" ? "Retry" : "Resume"}
            </button>
          ) : null}
          {download.status === "queued" && onPrioritize && !scheduleBlocked ? (
            <button type="button" className="row-action" onClick={() => onPrioritize(download.id)} aria-label={`Move ${download.fileName} to front of queue`}>
              Start next
            </button>
          ) : null}
          {download.status === "queued" && scheduleBlocked && onOpenScheduleSettings ? (
            <button type="button" className="row-action" onClick={onOpenScheduleSettings} aria-label="Open download schedule settings">
              Schedule settings
            </button>
          ) : null}
          {canCancel ? (
            <button type="button" className="row-action danger" onClick={() => onCancel(download.id)} aria-label={`Cancel ${download.fileName}`}>
              Cancel
            </button>
          ) : null}
          {canDelete ? (
            <button type="button" className="row-action" onClick={() => onDelete(download.id)} aria-label={`Remove ${download.fileName}`}>
              Remove
            </button>
          ) : null}
        </div>
      </div>

      {/* Expanded detail panel */}
      {expanded && (
        <div className="download-detail">
          <dl className="download-detail-grid">
            <div>
              <dt>URL</dt>
              <dd className="truncate" title={download.url}>{download.url}</dd>
            </div>
            <div>
              <dt>Destination</dt>
              <dd className="truncate" title={download.destination}>{download.destination}</dd>
            </div>
            {download.completedAt && (
              <div>
                <dt>Completed</dt>
                <dd>{formatAdded(download.completedAt)}</dd>
              </div>
            )}
            {etaLabel && (
              <div>
                <dt>ETA</dt>
                <dd>{etaLabel}</dd>
              </div>
            )}
            {download.retryCount > 0 && (
              <div>
                <dt>Retries</dt>
                <dd>{download.retryCount}/{download.maxRetries}</dd>
              </div>
            )}
            {download.error && (
              <div>
                <dt>Error</dt>
                <dd className="text-danger">{download.error}</dd>
              </div>
            )}
            {download.totalBytes && download.downloadedBytes > 0 && (
              <div>
                <dt>Downloaded</dt>
                <dd>{formatBytes(download.downloadedBytes)} / {totalBytesLabel}</dd>
              </div>
            )}
            {!download.totalBytes && (
              <div>
                <dt>Size</dt>
                <dd>Unknown content length</dd>
              </div>
            )}
          </dl>

          {onUpdateOptions ? (
            <div className="download-quick-edit" onClick={(event) => event.stopPropagation()}>
              <label>
                <span>Limit MiB/s</span>
                <input
                  value={speedDraft}
                  onChange={(event) => setSpeedDraft(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault();
                      void saveOptions();
                    }
                  }}
                  inputMode="decimal"
                  placeholder="Unlimited"
                  aria-label={`Speed limit for ${download.fileName}`}
                />
              </label>
              <label>
                <span>Max retries</span>
                <input
                  value={maxRetriesDraft}
                  onChange={(event) => setMaxRetriesDraft(event.target.value)}
                  inputMode="numeric"
                  placeholder="3"
                  aria-label={`Maximum retries for ${download.fileName}`}
                />
              </label>
              <button type="button" className="detail-action" onClick={saveOptions} disabled={savingOptions}>
                {savingOptions ? "Saving" : "Save"}
              </button>
            </div>
          ) : null}

          {isComplete && onVerifyChecksum ? (
            <div className="checksum-panel" onClick={(event) => event.stopPropagation()}>
              <label>
                <span>Expected SHA256</span>
                <input
                  value={checksumDraft}
                  onChange={(event) => setChecksumDraft(event.target.value)}
                  placeholder="Paste 64-character hash"
                  aria-label={`Expected SHA256 for ${download.fileName}`}
                />
              </label>
              <button type="button" className="detail-action" onClick={verifyChecksum} disabled={verifying}>
                {verifying ? "Checking" : "Verify"}
              </button>
              <span
                className={clsx(
                  "checksum-result",
                  checksumResult?.matched === true && "is-ok",
                  checksumResult?.matched === false && "is-bad",
                )}
              >
                {checksumResult
                  ? checksumResult.matched == null
                    ? `SHA256 ${checksumResult.computedSha256.slice(0, 12)}...`
                    : checksumResult.matched
                      ? "Verified"
                      : "Mismatch"
                  : download.checksumSha256
                    ? "Stored"
                    : "Not checked"}
              </span>
            </div>
          ) : null}

          {isComplete && onRename && showRename ? (
            <div className="download-quick-edit" onClick={(event) => event.stopPropagation()}>
              <label>
                <span>New name</span>
                <input
                  value={renameDraft}
                  onChange={(event) => setRenameDraft(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault();
                      void doRename();
                    }
                  }}
                  placeholder={download.fileName}
                  aria-label={`New name for ${download.fileName}`}
                />
              </label>
              <button
                type="button"
                className="detail-action"
                onClick={doRename}
                disabled={renaming || !renameDraft.trim()}
              >
                {renaming ? "Renaming" : "Save"}
              </button>
              <button
                type="button"
                className="detail-action"
                onClick={() => setShowRename(false)}
              >
                Cancel
              </button>
            </div>
          ) : null}

          <div className="download-detail-actions">
            {canDownloadAgain && onDownloadAgain ? (
              <button
                type="button"
                className="detail-action"
                onClick={() => onDownloadAgain(download.url)}
              >
                Download again
              </button>
            ) : null}
            {isComplete && onOpenFile && (
              <button
                type="button"
                className="detail-action"
                onClick={() => onOpenFile(download.id)}
              >
                Open file
              </button>
            )}
            {isComplete && onRevealInExplorer && (
              <button
                type="button"
                className="detail-action"
                onClick={() => onRevealInExplorer(download.id)}
              >
                Reveal in folder
              </button>
            )}
            {isComplete && onMove && (
              <button
                type="button"
                className="detail-action"
                onClick={() => onMove(download.id)}
              >
                Move
              </button>
            )}
            {isComplete && onRename && (
              <button
                type="button"
                className="detail-action"
                onClick={() => { setRenameDraft(download.fileName); setShowRename(true); }}
              >
                Rename
              </button>
            )}
            <button type="button" className="detail-action" onClick={copyUrl}>
              {copied ? "Copied!" : "Copy URL"}
            </button>
            <button type="button" className="detail-action" onClick={copyDestination}>
              {copiedPath ? "Copied!" : "Copy path"}
            </button>
            {download.error ? (
              <button type="button" className="detail-action" onClick={copyError}>
                {copiedError ? "Copied!" : "Copy error"}
              </button>
            ) : null}
          </div>
        </div>
      )}
    </article>
  );
});

const addedLabelCache = new Map<string, string>();

function formatAdded(value: string): string {
  const cached = addedLabelCache.get(value);
  if (cached !== undefined) return cached;

  const date = new Date(value);
  let label = "";
  if (!Number.isNaN(date.getTime())) {
    const today = new Date();
    const sameDay =
      date.getFullYear() === today.getFullYear() &&
      date.getMonth() === today.getMonth() &&
      date.getDate() === today.getDate();

    label = sameDay
      ? `Today ${date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`
      : date.toLocaleDateString([], { month: "short", day: "numeric" });
  }
  if (addedLabelCache.size >= 1024) addedLabelCache.clear();
  addedLabelCache.set(value, label);
  return label;
}

