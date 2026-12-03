// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import { FormEvent, memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { clsx } from "clsx";
import type { PreflightResult, StartDownloadRequest } from "../lib/types";
import { orangeApi } from "../lib/tauri";
import { formatBytes } from "../lib/format";

const VIDEO_HOSTS = new Set([
  "youtube.com", "youtu.be", "bilibili.com", "b23.tv", "twitch.tv",
  "clips.twitch.tv", "vimeo.com", "dailymotion.com", "tiktok.com",
  "vm.tiktok.com", "twitter.com", "x.com", "instagram.com", "reddit.com",
  "v.redd.it", "facebook.com", "fb.watch", "nicovideo.jp", "rumble.com",
  "odysee.com", "streamable.com", "gfycat.com",
]);

function isVideoUrl(url: string): boolean {
  try {
    const parsed = new URL(url.trim());
    let host = parsed.hostname.toLowerCase();
    host = host.replace(/^(www\.|m\.|music\.)/, "");
    return VIDEO_HOSTS.has(host);
  } catch {
    return false;
  }
}

interface AddDownloadModalProps {
  open: boolean;
  initialUrl?: string;
  defaultDirectory?: string;
  defaultSpeedLimitBps?: number | null;
  existingUrls?: readonly string[];
  onClose: () => void;
  onSubmit: (requests: StartDownloadRequest[]) => Promise<void>;
  onVideoUrl?: (url: string) => void;
}

const EMPTY_URLS: readonly string[] = [];

function canonicalizeUrl(value: string): string {
  try {
    return new URL(value.trim()).href;
  } catch {
    return value.trim().toLowerCase();
  }
}

function expandNumericSequence(url: string): string[] {
  const match = url.match(/\[(\d+)-(\d+)(?::(\d+))?\]/);
  if (!match || match.index === undefined) return [url];

  const start = Number(match[1]);
  const end = Number(match[2]);
  const step = match[3] ? Number(match[3]) : 1;
  if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || end < start || step < 1) {
    return [url];
  }

  const count = Math.floor((end - start) / step) + 1;
  if (count > 1000) return [url];

  const width = Math.max(match[1].length, match[2].length);
  const prefix = url.slice(0, match.index);
  const suffix = url.slice(match.index + match[0].length);
  const expanded: string[] = [];
  for (let value = start; value <= end; value += step) {
    expanded.push(prefix + String(value).padStart(width, "0") + suffix);
  }
  return expanded;
}

export function extractUrls(text: string): string[] {
  const matches = text.match(/https?:\/\/[^\s"'<>]+/gi);
  const extracted = matches ?? text.split(/[\n\r]+/).map((line) => line.trim()).filter(Boolean);
  return Array.from(new Set(extracted.flatMap((url) => expandNumericSequence(url.trim()))));
}


function validateUrl(url: string): string | null {
  try {
    const parsed = new URL(url.trim());
    if (!["http:", "https:"].includes(parsed.protocol)) return "Only HTTP and HTTPS links are supported.";
    if (parsed.username || parsed.password) return "URLs with embedded credentials are not supported.";
  } catch {
    return "Enter a valid download URL.";
  }
  return null;
}

export const AddDownloadModal = memo(function AddDownloadModal({
  open,
  initialUrl = "",
  defaultDirectory = "",
  defaultSpeedLimitBps = null,
  existingUrls = EMPTY_URLS,
  onClose,
  onSubmit,
  onVideoUrl,
}: AddDownloadModalProps) {
  const [urlText, setUrlText] = useState(initialUrl);
  const [fileName, setFileName] = useState("");
  const [directory, setDirectory] = useState(defaultDirectory);
  const [speedLimit, setSpeedLimit] = useState("");
  const [checksum, setChecksum] = useState("");
  const [startPaused, setStartPaused] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState("");
  const [preflight, setPreflight] = useState<PreflightResult | null>(null);
  const [preflighting, setPreflighting] = useState(false);
  const preflightRequest = useRef(0);
  const preflightTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const urls = useMemo(() => extractUrls(urlText), [urlText]);
  const existingUrlSet = useMemo(
    () => new Set(existingUrls.map(canonicalizeUrl)),
    [existingUrls],
  );
  const duplicateCount = useMemo(
    () => urls.filter((url) => existingUrlSet.has(canonicalizeUrl(url))).length,
    [urls, existingUrlSet],
  );
  const isMulti = urls.length > 1;
  const singleUrl = urls.length === 1 ? urls[0] : null;
  const singleUrlIsVideo = useMemo(
    () => (singleUrl ? isVideoUrl(singleUrl) : false),
    [singleUrl],
  );

  // Auto-detect clipboard URL when modal opens
  useEffect(() => {
    if (!open || initialUrl) return;
    let cancelled = false;
    navigator.clipboard.readText().catch(() => "").then((text) => {
      if (cancelled) return;
      const trimmed = text.trim();
      if (/^https?:\/\//i.test(trimmed)) {
        setUrlText(trimmed);
      }
    });
    return () => {
      cancelled = true;
    };
  }, [open, initialUrl]);

  useEffect(() => {
    if (open) {
      setUrlText(initialUrl);
      setFileName("");
      setDirectory(defaultDirectory);
      setSpeedLimit("");
      setChecksum("");
      setStartPaused(false);
      setError("");
      setPreflight(null);
    }
  }, [initialUrl, open, defaultDirectory]);

  // Preflight with debounce for single URL
  useEffect(() => {
    if (preflightTimer.current) clearTimeout(preflightTimer.current);
    if (!open || !singleUrl || !/^https?:\/\//i.test(singleUrl)) {
      setPreflight(null);
      return;
    }
    const requestId = ++preflightRequest.current;
    preflightTimer.current = setTimeout(async () => {
      setPreflighting(true);
      try {
        const result = await orangeApi.preflightCheck(singleUrl);
        if (preflightRequest.current !== requestId) return;
        setPreflight(result);
        if (result.fileName) {
          setFileName((current) => current || result.fileName || "");
        }
      } catch {
        if (preflightRequest.current === requestId) setPreflight(null);
      } finally {
        if (preflightRequest.current === requestId) setPreflighting(false);
      }
    }, 800);
    return () => {
      if (preflightTimer.current) clearTimeout(preflightTimer.current);
    };
  }, [singleUrl]);

  const parsedName = useMemo(() => {
    if (!singleUrl) return "";
    try {
      const parsed = new URL(singleUrl);
      const pathname = parsed.pathname.replace(/\/+$/, "");
      const slash = pathname.lastIndexOf("/");
      const segment = slash >= 0 ? pathname.slice(slash + 1) : pathname;
      return segment ? decodeURIComponent(segment) : "";
    } catch {
      return "";
    }
  }, [singleUrl]);

  const handleImportFile = useCallback(async (file: File | undefined) => {
    if (!file) return;
    if (file.size > 5 * 1024 * 1024) {
      setError("URL list files must be 5 MiB or smaller.");
      return;
    }
    try {
      const text = await file.text();
      setUrlText((current) => [current.trim(), text.trim()].filter(Boolean).join("\n"));
      setError("");
    } catch {
      setError("Could not read the selected URL list.");
    }
  }, []);

  const handlePickDirectory = useCallback(async () => {
    try {
      const picked = await orangeApi.pickDirectory();
      if (picked) setDirectory(picked);
    } catch {
      // user cancelled or not supported
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") onClose();
    }
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [open, onClose]);

  if (!open) return null;

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setError("");

    if (urls.length === 0) {
      setError("Enter at least one URL.");
      return;
    }

    for (const url of urls) {
      const err = validateUrl(url);
      if (err) { setError(`${url}: ${err}`); return; }
    }

    const numericLimit = Number(speedLimit);
    const speedLimitBps =
      Number.isFinite(numericLimit) && numericLimit > 0 ? Math.round(numericLimit * 1024 * 1024) : null;

    if (speedLimit.trim() && (!Number.isFinite(numericLimit) || numericLimit <= 0)) {
      setError("Speed limit must be a positive number, or blank for unlimited.");
      return;
    }

    const checksumSha256 = checksum.trim().toLowerCase();
    if (checksumSha256 && !/^[0-9a-f]{64}$/.test(checksumSha256)) {
      setError("SHA-256 checksum must be 64 hexadecimal characters.");
      return;
    }

    setSubmitting(true);
    try {
      const requests: StartDownloadRequest[] = urls.map((url) => ({
        url: url.trim(),
        fileName: !isMulti && fileName.trim() ? fileName.trim() : null,
        directory: directory.trim() || null,
        speedLimitBps,
        checksumSha256: !isMulti && checksumSha256 ? checksumSha256 : null,
        startPaused,
      }));
      await onSubmit(requests);
      setUrlText("");
      setFileName("");
      setDirectory(defaultDirectory);
      setSpeedLimit("");
      setChecksum("");
      setStartPaused(false);
      onClose();
    } catch (submitError) {
      setError(String(submitError));
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <div className="modal-backdrop fixed inset-0 z-40 grid place-items-center px-4">
      <form
        onSubmit={handleSubmit}
        className="modal-panel w-full max-w-xl animate-panel-in"
        role="dialog"
        aria-modal="true"
        aria-labelledby="add-download-title"
      >
        <div className="mb-5 flex items-start justify-between gap-4">
          <div>
            <p className="modal-eyebrow">New transfer</p>
            <h2 id="add-download-title" className="modal-title">Add download</h2>
            <p className="modal-subtitle mt-1">Paste links or numeric sequences like image[001-100].jpg</p>
          </div>
        </div>

        <label className="block">
          <span className="field-label">URL{isMulti ? `S (${urls.length})` : ""}</span>
          <textarea
            value={urlText}
            onChange={(event) => setUrlText(event.target.value)}
            autoFocus
            rows={isMulti ? Math.min(urls.length + 1, 6) : 1}
            className={clsx("field-input text-sm", isMulti && "font-mono text-xs")}
            placeholder="https://example.com/file.zip"
            aria-label="Download URLs"
          />
          <button
            type="button"
            className="secondary-button mt-2 h-8 px-3 text-xs"
            onClick={async () => {
              try {
                const text = await navigator.clipboard.readText();
                if (text.trim()) setUrlText((current) => (current.trim() ? `${current}\n${text}` : text));
              } catch {
                setError("Clipboard access is unavailable.");
              }
            }}
          >
            Paste clipboard
          </button>
        </label>

        <div className="mt-2 flex items-center gap-2">
          <input
            ref={fileInputRef}
            type="file"
            accept=".txt,text/plain"
            className="hidden"
            onChange={(event) => {
              void handleImportFile(event.target.files?.[0]);
              event.target.value = "";
            }}
          />
          <button
            type="button"
            onClick={() => fileInputRef.current?.click()}
            className="button-ghost h-8 px-3 text-xs"
          >
            Import URL list
          </button>
          <span className="text-xs text-text-muted">Plain-text files, one link per line</span>
        </div>

        {urls.some((url) => url.toLowerCase().startsWith("http://")) && (
          <div className="modal-warning mt-2" role="note">
            Plain HTTP URLs are not encrypted or integrity-protected.
          </div>
        )}

        {/* Video URL banner */}
        {singleUrl && singleUrlIsVideo && onVideoUrl && (
          <div className="mt-2 flex items-center gap-3 rounded-lg border border-accent/30 bg-accent/10 px-3 py-2">
            <span className="text-sm">Video URL detected</span>
            <button
              type="button"
              onClick={() => { onClose(); onVideoUrl(singleUrl); }}
              className="button-cta h-8 px-3 text-xs ml-auto"
            >
              Pick quality &amp; download
            </button>
          </div>
        )}

        {duplicateCount > 0 && (
          <div className="mt-2 rounded-lg border border-warn/40 bg-warn/10 px-3 py-2 text-sm text-warn">
            {duplicateCount === 1
              ? "This URL is already in your download history."
              : `${duplicateCount} of these URLs are already in your download history.`}
          </div>
        )}

        {/* Preflight hint */}
        {singleUrl && !singleUrlIsVideo && (
          <div className="modal-hint mt-2 min-h-[18px]">
            {preflighting && <span>Checking server…</span>}
            {!preflighting && preflight && (
              <span className="flex flex-wrap gap-x-3 gap-y-0.5">
                {preflight.contentLength != null && (
                  <span>{formatBytes(preflight.contentLength)}</span>
                )}
                {preflight.contentLength == null && (
                  <span className="text-warn">Unknown size</span>
                )}
                {preflight.contentType && <span>{preflight.contentType}</span>}
                {preflight.supportsRange ? (
                  <span className="text-success">✓ Resumable</span>
                ) : (
                  <span className="text-warn">⚠ Resume not supported</span>
                )}
              </span>
            )}
          </div>
        )}

        {!isMulti && (
          <div className="mt-4 grid grid-cols-2 gap-4">
            <label className="block">
              <span className="field-label">Filename</span>
              <input
                value={fileName}
                onChange={(event) => setFileName(event.target.value)}
                className="field-input h-12 text-sm"
                placeholder={preflight?.fileName || parsedName || "Auto"}
                aria-label="Filename"
              />
            </label>

            <label className="block">
              <span className="field-label">Limit MiB/s</span>
              <input
                value={speedLimit}
                onChange={(event) => setSpeedLimit(event.target.value)}
                inputMode="decimal"
                className="field-input h-12 text-sm"
                placeholder={defaultSpeedLimitBps ? `Default ${(defaultSpeedLimitBps / 1024 / 1024).toFixed(1)}` : "Unlimited"}
                aria-label="Speed limit in megabytes per second"
              />
            </label>

            <label className="col-span-2 block">
              <span className="field-label">SHA-256 checksum (optional)</span>
              <input
                value={checksum}
                onChange={(event) => setChecksum(event.target.value)}
                className="field-input h-12 font-mono text-xs"
                placeholder="Verify completed bytes against a 64-character hash"
                aria-label="Expected SHA-256 checksum"
                spellCheck={false}
              />
            </label>
          </div>
        )}

        {/* Save-to folder */}
        <div className="mt-4">
          <span className="field-label">Save to</span>
          <div className="flex gap-2">
            <input
              value={directory}
              onChange={(e) => setDirectory(e.target.value)}
              className="field-input h-12 min-w-0 flex-1 text-sm"
              placeholder="Default download folder"
              aria-label="Save to folder"
            />
            <button
              type="button"
              onClick={handlePickDirectory}
              className="button-ghost h-12 px-3 text-sm"
              aria-label="Browse for save folder"
            >
              Browse
            </button>
          </div>
        </div>

        {isMulti && (
          <div className="mt-4">
            <span className="field-label">Limit MiB/s</span>
            <input
              value={speedLimit}
              onChange={(event) => setSpeedLimit(event.target.value)}
              inputMode="decimal"
              className="field-input h-12 text-sm"
              placeholder="Unlimited"
              aria-label="Speed limit in megabytes per second"
            />
          </div>
        )}

        <label className="mt-4 flex items-center gap-2 text-sm">
          <input
            type="checkbox"
            checked={startPaused}
            onChange={(event) => setStartPaused(event.target.checked)}
          />
          <span>Start paused</span>
        </label>

        {error ? <div className="form-error">{error}</div> : null}

        <div className="mt-6 flex justify-end gap-3">
          <button
            type="button"
            onClick={onClose}
            className="button-ghost h-11 px-4"
            aria-label="Cancel add download"
          >
            Cancel
          </button>
          <button
            type="submit"
            disabled={submitting || urls.length === 0}
            className="button-cta h-11 px-4"
            aria-label={isMulti ? `Add ${urls.length} downloads` : "Add download"}
          >
            {submitting ? "Adding…" : isMulti ? `Add ${urls.length} downloads` : "Add download"}
          </button>
        </div>
      </form>
    </div>
  );
});
