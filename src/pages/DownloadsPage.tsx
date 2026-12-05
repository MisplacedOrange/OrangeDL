// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import { startTransition, useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { clsx } from "clsx";
import { AddDownloadModal, extractUrls } from "../components/AddDownloadModal";
import { VideoDownloadModal } from "../components/VideoDownloadModal";
import { DownloadCard } from "../components/DownloadCard";
import type {
  AppSettings,
  ChecksumResult,
  Download,
  DownloadSummary,
  StartDownloadRequest,
  StartVideoDownloadRequest,
  UpdateDownloadOptionsRequest,
} from "../lib/types";
import { formatBytes, formatSpeed } from "../lib/format";

const filenameCollator = new Intl.Collator(undefined, { sensitivity: "base" });
const ACTIVE_STATUSES: ReadonlySet<Download["status"]> = new Set(["queued", "downloading", "paused"]);
const createdAtMillisCache = new Map<string, number>();
const sourceNameCache = new WeakMap<Download, string>();
const searchTextCache = new WeakMap<Download, string>();

const STATUS_SORT_ORDER: Record<string, number> = {
  downloading: 0,
  queued: 1,
  paused: 2,
  failed: 3,
  completed: 4,
  cancelled: 5,
};

function createdAtMillis(download: Download): number {
  const cached = createdAtMillisCache.get(download.id);
  if (cached !== undefined) return cached;

  const parsed = Date.parse(download.createdAt);
  const value = Number.isNaN(parsed) ? 0 : parsed;
  createdAtMillisCache.set(download.id, value);
  return value;
}

function pruneCreatedAtMillisCache(downloads: Download[]): void {
  const live = new Set(downloads.map((download) => download.id));
  for (const key of createdAtMillisCache.keys()) {
    if (!live.has(key)) createdAtMillisCache.delete(key);
  }
}

interface DownloadsPageProps {
  downloads: Download[];
  summary: DownloadSummary;
  loading: boolean;
  loadError: string;
  settings: AppSettings;
  onRefresh: () => Promise<void>;
  onStartDownloads: (requests: StartDownloadRequest[]) => Promise<void>;
  onStartVideoDownload: (request: StartVideoDownloadRequest) => Promise<void>;
  onPauseDownload: (id: string) => void;
  onResumeDownload: (id: string) => void;
  onPrioritizeDownload: (id: string) => void;
  onCancelDownload: (id: string) => void;
  onDeleteDownload: (id: string) => void;
  onPauseDownloads: (ids: string[]) => Promise<void>;
  onResumeDownloads: (ids: string[]) => Promise<void>;
  onCancelDownloads: (ids: string[]) => Promise<void>;
  onDeleteDownloads: (ids: string[]) => Promise<void>;
  onUpdateDownloadOptions: (request: UpdateDownloadOptionsRequest) => Promise<void>;
  onVerifyDownloadChecksum: (id: string, expectedSha256?: string | null) => Promise<ChecksumResult>;
  onOpenFile: (id: string) => void;
  onRevealInExplorer: (id: string) => void;
  onMoveDownload: (id: string) => void;
  onRenameDownload: (id: string, newName: string) => Promise<void>;
  onPauseAll: () => void;
  onResumeAll: () => void;
  onRetryFailed: () => void;
  onClearCompleted: () => void;
  onClearCancelled: () => void;
  onClearFailed: () => void;
  onCleanupHistory: () => void;
  onNavigateToSettings: () => void;
  openAddModal?: boolean;
  addModalInitialUrl?: string;
  onAddModalOpened?: () => void;
}

// --- Constants & utilities ---------------------------------------------------

type FilterId = "all" | "active" | "completed" | "failed";
type SortId = "newest" | "oldest" | "name" | "size" | "progress" | "status" | "eta";

const filters: Array<{ id: FilterId; label: string }> = [
  { id: "all", label: "All" },
  { id: "active", label: "Active" },
  { id: "completed", label: "Completed" },
  { id: "failed", label: "Failed" },
];

const sortOptions: Array<{ id: SortId; label: string }> = [
  { id: "newest", label: "Newest first" },
  { id: "oldest", label: "Oldest first" },
  { id: "name", label: "Name A–Z" },
  { id: "size", label: "Largest first" },
  { id: "progress", label: "Progress" },
  { id: "status", label: "Status" },
  { id: "eta", label: "Time remaining" },
];

function readStoredValue(key: string): string | null {
  try {
    return window.localStorage.getItem(key);
  } catch {
    return null;
  }
}

function storeValue(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Persistence is optional; keep the queue usable for this session.
  }
}

function storedSort(): SortId {
  const value = readStoredValue("orangedl.downloadSort");
  if (value === "newest") return value;
  if (value === "oldest") return value;
  if (value === "name") return value;
  if (value === "size") return value;
  if (value === "progress") return value;
  return "newest";
}

function storedFilter(): FilterId {
  const value = readStoredValue("orangedl.downloadFilter");
  return filters.some((option) => option.id === value) ? value as FilterId : "all";
}

function storedCompactMode(): boolean {
  return readStoredValue("orangedl.compactDownloads") === "true";
}

function storedPinnedIds(): Set<string> {
  try {
    const value = JSON.parse(readStoredValue("orangedl.pinnedDownloads") ?? "[]");
    return new Set(Array.isArray(value) ? value.filter((id): id is string => typeof id === "string") : []);
  } catch {
    return new Set();
  }
}

function fileTypeName(fileName: string): string {
  const extension = fileName.split(".").pop()?.toLowerCase() ?? "";
  if (["mp4", "mkv", "avi", "mov", "webm", "m4v"].includes(extension)) return "Videos";
  if (["mp3", "flac", "wav", "ogg", "opus", "m4a", "aac"].includes(extension)) return "Audio";
  if (["jpg", "jpeg", "png", "gif", "webp", "avif", "bmp", "svg"].includes(extension)) return "Images";
  if (["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst"].includes(extension)) return "Archives";
  if (["pdf", "doc", "docx", "txt", "md", "xls", "xlsx", "ppt", "pptx", "csv"].includes(extension)) return "Documents";
  if (["exe", "msi", "dmg", "pkg", "deb", "rpm", "appimage"].includes(extension)) return "Programs";
  return "Other";
}

function downloadSourceName(download: Download): string {
  const cached = sourceNameCache.get(download);
  if (cached !== undefined) return cached;

  let name = "Unknown source";
  try {
    name = new URL(download.url).hostname.replace(/^www\./, "").toLowerCase() || name;
  } catch {
    // Keep the fallback for malformed persisted URLs.
  }
  sourceNameCache.set(download, name);
  return name;
}


function downloadSearchText(download: Download): string {
  const cached = searchTextCache.get(download);
  if (cached !== undefined) return cached;

  const text = `${download.fileName}\n${download.url}\n${download.destination}\n${download.error ?? ""}`.toLowerCase();
  searchTextCache.set(download, text);
  return text;
}


function csvValue(value: unknown): string {
  const text = value == null ? "" : String(value);
  return `"${text.includes('"') ? text.replace(/"/g, '""') : text}"`;
}

function historyCsv(downloads: Download[]): string {
  const headers = [
    "id",
    "url",
    "fileName",
    "destination",
    "status",
    "downloadedBytes",
    "totalBytes",
    "createdAt",
    "updatedAt",
    "error",
  ];
  const rows = new Array<string>(downloads.length + 1);
  rows[0] = headers.join(",");
  for (const [index, download] of downloads.entries()) {
    rows[index + 1] = [
      csvValue(download.id),
      csvValue(download.url),
      csvValue(download.fileName),
      csvValue(download.destination),
      csvValue(download.status),
      csvValue(download.downloadedBytes),
      csvValue(download.totalBytes),
      csvValue(download.createdAt),
      csvValue(download.updatedAt),
      csvValue(download.error),
    ].join(",");
  }
  return rows.join("\n");
}

function exportFile(fileName: string, mimeType: string, body: string) {
  const blob = new Blob([body], { type: mimeType });
  const href = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = href;
  link.download = fileName;
  document.body.appendChild(link);
  link.click();
  link.remove();
  window.setTimeout(() => URL.revokeObjectURL(href), 1_000);
}

function parseImportDefinitions(text: string): StartDownloadRequest[] {
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    return [];
  }
  const values = Array.isArray(parsed) ? parsed : [parsed];
  const requests: StartDownloadRequest[] = [];
  for (const value of values) {
    if (typeof value === "string") {
      requests.push({ url: value });
      continue;
    }
    if (!value || typeof value !== "object") continue;
    const record = value as Record<string, unknown>;
    if (typeof record.url !== "string") continue;
    requests.push({
      url: record.url,
      fileName: typeof record.fileName === "string" ? record.fileName : null,
      directory: typeof record.directory === "string" ? record.directory : null,
      speedLimitBps:
        typeof record.speedLimitBps === "number" && record.speedLimitBps > 0
          ? record.speedLimitBps
          : null,
    });
  }
  return requests;
}


function minuteClock(minute: number): string {
  const hours = Math.floor(minute / 60).toString().padStart(2, "0");
  const minutes = (minute % 60).toString().padStart(2, "0");
  return `${hours}:${minutes}`;
}

function outsideDownloadSchedule(settings: AppSettings): boolean {
  if (!settings.downloadScheduleEnabled) return false;
  const start = settings.downloadScheduleStartMinute;
  const end = settings.downloadScheduleEndMinute;
  if (start == null || end == null) return false;
  const now = new Date();
  const minute = now.getHours() * 60 + now.getMinutes();
  const inside = start <= end ? minute >= start && minute < end : minute >= start || minute < end;
  return !inside;
}

function formatClockTime(value: string): string {
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? "later" : date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function recoveryActionText(download: Download, settings: AppSettings, scheduleBlocked: boolean): string | null {
  if (download.status === "paused") {
    return download.downloadedBytes > 0
      ? "Paused — partial file kept. Resume continues recovery."
      : "Paused — Resume when ready.";
  }
  if (download.status === "failed") {
    return download.downloadedBytes > 0
      ? "Failed — Retry resumes usable partial data or safely restarts it."
      : "Failed — Retry starts the transfer again.";
  }
  if (download.status !== "queued") return null;
  const start = settings.downloadScheduleStartMinute;
  const end = settings.downloadScheduleEndMinute;
  const window = start != null && end != null ? `${minuteClock(start)}–${minuteClock(end)}` : "the configured window";
  if (download.nextRetryAt && Date.parse(download.nextRetryAt) > Date.now()) {
    const retryAt = formatClockTime(download.nextRetryAt);
    return scheduleBlocked
      ? `Retry waiting until ${retryAt}; scheduled queue ${window} is also closed.`
      : `Retry waiting until ${retryAt} — Start next runs it now.`;
  }
  if (scheduleBlocked) {
    return `Waiting for scheduled queue ${window} — automatic starts are paused.`;
  }
  return "Waiting for a free download slot — Start next moves it forward.";
}

// --- Component ---------------------------------------------------------------

export function DownloadsPage({
  downloads,
  summary,
  loading,
  loadError,
  settings,
  onRefresh,
  onStartDownloads,
  onStartVideoDownload,
  onPauseDownload,
  onResumeDownload,
  onPrioritizeDownload,
  onCancelDownload,
  onDeleteDownload,
  onPauseDownloads,
  onResumeDownloads,
  onCancelDownloads,
  onDeleteDownloads,
  onUpdateDownloadOptions,
  onVerifyDownloadChecksum,
  onOpenFile,
  onRevealInExplorer,
  onMoveDownload,
  onRenameDownload,
  onPauseAll,
  onResumeAll,
  onRetryFailed,
  onClearCompleted,
  onClearCancelled,
  onClearFailed,
  onCleanupHistory,
  onNavigateToSettings,
  openAddModal,
  addModalInitialUrl,
  onAddModalOpened,
}: DownloadsPageProps) {
  // --- State -----------------------------------------------------------------

  const [modalOpen, setModalOpen] = useState(false);
  const [draftUrl, setDraftUrl] = useState("");
  const [videoModalOpen, setVideoModalOpen] = useState(false);
  const [videoModalUrl, setVideoModalUrl] = useState("");

  const closeAddModal = useCallback(() => setModalOpen(false), []);
  const openVideoModal = useCallback((url: string) => {
    setVideoModalUrl(url);
    setVideoModalOpen(true);
  }, []);
  const closeVideoModal = useCallback(() => setVideoModalOpen(false), []);
  const [search, setSearch] = useState("");
  const deferredSearch = useDeferredValue(search);
  const [filter, setFilter] = useState<FilterId>(storedFilter);
  const [sort, setSort] = useState<SortId>(storedSort);
  const [source, setSource] = useState("all");
  const [typeFilter, setTypeFilter] = useState("all");
  const [compact, setCompact] = useState(storedCompactMode);
  const [pinnedIds, setPinnedIds] = useState<Set<string>>(storedPinnedIds);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set());
  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => new Set());
  const [dragActive, setDragActive] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  const [online, setOnline] = useState(() => navigator.onLine);
  const searchRef = useRef<HTMLInputElement>(null);
  const importInputRef = useRef<HTMLInputElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const tableRef = useRef<HTMLDivElement>(null);

  // --- Derived state ---------------------------------------------------------

  const totalSpeed = summary.totalSpeedBps;

  const speedHistoryRef = useRef<{ source: Download[]; values: number[] }>({
    source: downloads,
    values: [],
  });
  if (speedHistoryRef.current.source !== downloads) {
    const values = [...speedHistoryRef.current.values, totalSpeed].slice(-60);
    speedHistoryRef.current = { source: downloads, values };
  }
  const speedHistory = speedHistoryRef.current.values;
  const speedPeak = Math.max(...speedHistory, 1);
  const speedPoints = speedHistory
    .map((value, index) => {
      const x = (index / Math.max(speedHistory.length - 1, 1)) * 116 + 2;
      const y = 26 - (value / speedPeak) * 22;
      return `${x.toFixed(1)},${y.toFixed(1)}`;
    })
    .join(" ");

  const queueMetrics = useMemo(() => {
    let downloadedBytes = 0;
    let totalBytes = 0;
    let unknownSizeCount = 0;
    let active = 0;
    let completed = 0;
    let failed = 0;
    const sourceCounts = new Map<string, number>();

    for (const download of downloads) {
      if (ACTIVE_STATUSES.has(download.status)) {
        active += 1;
        if (download.totalBytes && download.totalBytes > 0) {
          totalBytes += download.totalBytes;
          downloadedBytes += Math.min(download.downloadedBytes, download.totalBytes);
        } else {
          unknownSizeCount += 1;
        }
      }
      if (download.status === "completed") completed += 1;
      if (download.status === "failed") failed += 1;

      const name = downloadSourceName(download);
      sourceCounts.set(name, (sourceCounts.get(name) ?? 0) + 1);
    }

    return {
      aggregateProgress: {
        downloadedBytes,
        totalBytes,
        unknownSizeCount,
        percent: totalBytes > 0 ? Math.round((downloadedBytes / totalBytes) * 100) : null,
      },
      sourceOptions: [...sourceCounts]
        .map(([name, count]) => ({ name, count }))
        .sort((a, b) => filenameCollator.compare(a.name, b.name)),
      filterCounts: { all: downloads.length, active, completed, failed },
    };
  }, [downloads]);
  const { sourceOptions, filterCounts } = queueMetrics;
  const activeSource =
    source === "all" || sourceOptions.some((option) => option.name === source)
      ? source
      : "all";

  const typeOptions = useMemo(() => {
    const counts = new Map<string, number>();
    for (const download of downloads) {
      const name = fileTypeName(download.fileName);
      counts.set(name, (counts.get(name) ?? 0) + 1);
    }
    return [...counts]
      .map(([name, count]) => ({ name, count }))
      .sort((a, b) => filenameCollator.compare(a.name, b.name));
  }, [downloads]);
  const activeType =
    typeFilter === "all" || typeOptions.some((option) => option.name === typeFilter)
      ? typeFilter
      : "all";

  const existingDownloadUrls = useMemo(() => downloads.map((download) => download.url), [downloads]);

  const visibleDownloads = useMemo(() => {
    const needle = deferredSearch.trim().toLowerCase();
    const matches = downloads.filter((download) => {
      const searchText = needle ? downloadSearchText(download) : "";
      const matchesSearch = !needle || searchText.includes(needle);
      const matchesFilter =
        filter === "all" ||
        (filter === "active" && ACTIVE_STATUSES.has(download.status)) ||
        download.status === filter;
      const matchesSource = activeSource === "all" || downloadSourceName(download) === activeSource;
      const matchesType = activeType === "all" || fileTypeName(download.fileName) === activeType;
      return matchesSearch && matchesFilter && matchesSource && matchesType;
    });
    if (sort === "newest" && pinnedIds.size === 0) {
      return matches;
    }
    return [...matches].sort((a, b) => {
      const pinnedOrder = Number(pinnedIds.has(b.id)) - Number(pinnedIds.has(a.id));
      if (pinnedOrder !== 0) return pinnedOrder;
      if (sort === "oldest") return createdAtMillis(a) - createdAtMillis(b);
      if (sort === "name") return filenameCollator.compare(a.fileName, b.fileName);
      if (sort === "size") return (b.totalBytes ?? -1) - (a.totalBytes ?? -1);
      if (sort === "progress") return b.progress - a.progress;
      if (sort === "status") {
        return (STATUS_SORT_ORDER[a.status] ?? 99) - (STATUS_SORT_ORDER[b.status] ?? 99);
      }
      if (sort === "eta") {
        return (a.etaSeconds ?? Number.MAX_SAFE_INTEGER) - (b.etaSeconds ?? Number.MAX_SAFE_INTEGER);
      }
      return createdAtMillis(b) - createdAtMillis(a);
    });
  }, [activeSource, activeType, downloads, filter, deferredSearch, pinnedIds, sort]);

  const queuePositions = useMemo(() => {
    const queued = downloads
      .filter((download) => download.status === "queued")
      .sort((a, b) => Date.parse(a.queuedAt ?? a.createdAt) - Date.parse(b.queuedAt ?? b.createdAt));
    return new Map(queued.map((download, index) => [download.id, index + 1]));
  }, [downloads]);

  const scheduleBlocked = outsideDownloadSchedule(settings);
  const useVirtualRows = visibleDownloads.length >= 50;
  const rowGap = compact ? 2 : 8;
  const rowVirtualizer = useVirtualizer({
    count: useVirtualRows ? visibleDownloads.length : 0,
    getScrollElement: () => tableRef.current,
    estimateSize: () => (compact ? 48 : 70),
    getItemKey: (index) => visibleDownloads[index]?.id ?? index,
    overscan: 4,
    scrollMargin: 31,
  });


  // --- Effects ---------------------------------------------------------------

  useEffect(() => {
    pruneCreatedAtMillisCache(downloads);
  }, [downloads]);

  useEffect(() => {
    storeValue("orangedl.downloadSort", sort);
  }, [sort]);

  useEffect(() => {
    storeValue("orangedl.downloadFilter", filter);
  }, [filter]);

  useEffect(() => {
    storeValue("orangedl.compactDownloads", String(compact));
  }, [compact]);

  useEffect(() => {
    storeValue("orangedl.pinnedDownloads", JSON.stringify([...pinnedIds]));
  }, [pinnedIds]);

  useEffect(() => {
    function handleOnline() {
      setOnline(true);
    }
    function handleOffline() {
      setOnline(false);
    }
    window.addEventListener("online", handleOnline);
    window.addEventListener("offline", handleOffline);
    return () => {
      window.removeEventListener("online", handleOnline);
      window.removeEventListener("offline", handleOffline);
    };
  }, []);

  useEffect(() => {
    document.title = summary.active > 0 ? `(${summary.active}) OrangeDL` : "OrangeDL";
    return () => {
      document.title = "OrangeDL";
    };
  }, [summary.active]);

  // Close the More menu on outside click or Escape
  useEffect(() => {
    if (!menuOpen) return;
    function handlePointerDown(event: MouseEvent) {
      if (!(event.target instanceof Node)) return;
      if (menuRef.current && !menuRef.current.contains(event.target)) {
        setMenuOpen(false);
      }
    }
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") setMenuOpen(false);
    }
    window.addEventListener("mousedown", handlePointerDown);
    window.addEventListener("keydown", handleKeyDown);
    return () => {
      window.removeEventListener("mousedown", handlePointerDown);
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, [menuOpen]);

  // Open modal when triggered externally (tray / deep link)
  useEffect(() => {
    if (openAddModal) {
      setDraftUrl(addModalInitialUrl ?? "");
      setModalOpen(true);
      onAddModalOpened?.();
    }
  }, [openAddModal, addModalInitialUrl, onAddModalOpened]);

  // Keyboard shortcuts
  useEffect(() => {
    function handleKeyDown(event: KeyboardEvent) {
      const tag = event.target instanceof HTMLElement ? event.target.tagName : "";
      const isInput = tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT";

      if (event.ctrlKey || event.metaKey) {
        if (event.key === "n") {
          event.preventDefault();
          setDraftUrl("");
          setModalOpen(true);
        } else if (event.key === "f") {
          event.preventDefault();
          searchRef.current?.focus();
        } else if (event.key === ",") {
          event.preventDefault();
          onNavigateToSettings();
        }
        return;
      }

      if (isInput) return;
      if (event.key === "?") {
        event.preventDefault();
        setShortcutsOpen(true);
      } else if (event.key === "Escape") {
        setShortcutsOpen(false);
      }
    }

    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [onNavigateToSettings]);

  // --- Handlers --------------------------------------------------------------

  const openWithUrl = useCallback((url: string) => {
    setDraftUrl(url);
    setModalOpen(true);
  }, []);

  useEffect(() => {
    const liveIds = new Set(downloads.map((download) => download.id));
    setSelectedIds((current) => {
      const next = new Set([...current].filter((id) => liveIds.has(id)));
      return next.size === current.size ? current : next;
    });
  }, [downloads]);

  const toggleSelected = useCallback((id: string) => {
    setSelectedIds((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  const clearSelection = useCallback(() => {
    setSelectedIds((current) => (current.size === 0 ? current : new Set()));
  }, []);

  const runSelectionAction = useCallback(
    (action: (ids: string[]) => Promise<void>) => {
      const ids = [...selectedIds];
      clearSelection();
      void action(ids);
    },
    [selectedIds, clearSelection],
  );

  const selectedUrls = useMemo(
    () => downloads.filter((download) => selectedIds.has(download.id)).map((download) => download.url),
    [downloads, selectedIds],
  );

  const togglePinned = useCallback((id: string) => {
    setPinnedIds((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  const toggleExpanded = useCallback((id: string) => {
    setExpandedIds((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);


  async function handleDrop(event: React.DragEvent<HTMLDivElement>) {
    event.preventDefault();
    setDragActive(false);
    if (event.dataTransfer.files.length > 0) {
      const readers: Array<Promise<string>> = [];
      for (const file of Array.from(event.dataTransfer.files)) {
        if (file.type.startsWith("text/") || /\.(txt|url|json)$/i.test(file.name)) {
          readers.push(file.text());
        }
      }
      const texts = await Promise.all(readers);
      const urls = extractUrls(texts.join("\n"));
      if (urls.length > 0) openWithUrl(urls.join("\n"));
      return;
    }
    const text =
      event.dataTransfer.getData("text/uri-list") ||
      event.dataTransfer.getData("text/plain");
    const urls = extractUrls(text);
    if (urls.length > 0) openWithUrl(urls.join("\n"));
  }

  async function handleImportFile(file: File) {
    const text = await file.text();
    if (/\.json$/i.test(file.name)) {
      const requests = parseImportDefinitions(text);
      if (requests.length > 0) await onStartDownloads(requests);
      return;
    }

    const requests = extractUrls(text).map((url) => ({ url }));
    if (requests.length > 0) await onStartDownloads(requests);
  }

  // --- Render ----------------------------------------------------------------

  const statusPresence = useMemo(() => {
    let active = false;
    let paused = false;
    let cancelled = false;
    for (const download of downloads) {
      if (download.status === "downloading" || download.status === "queued") active = true;
      else if (download.status === "paused") paused = true;
      else if (download.status === "cancelled") cancelled = true;
      if (active && paused && cancelled) break;
    }
    return { active, paused, cancelled };
  }, [downloads]);
  const hasActive = statusPresence.active;
  const hasPaused = statusPresence.paused;
  const hasFailed = summary.failed > 0;
  const hasCompleted = summary.completed > 0;
  const hasCancelled = statusPresence.cancelled;

  function renderDownloadCard(download: Download) {
    return (
      <DownloadCard
        key={download.id}
        download={download}
        pinned={pinnedIds.has(download.id)}
        queuePosition={queuePositions.get(download.id)}
        recoveryActionText={recoveryActionText(download, settings, scheduleBlocked)}
        scheduleBlocked={scheduleBlocked}
        onOpenScheduleSettings={onNavigateToSettings}
        expanded={expandedIds.has(download.id)}
        selected={selectedIds.has(download.id)}
        onToggleSelected={toggleSelected}
        onTogglePinned={togglePinned}
        onToggleExpanded={toggleExpanded}
        onDownloadAgain={openWithUrl}
        onPause={onPauseDownload}
        onResume={onResumeDownload}
        onPrioritize={onPrioritizeDownload}
        onCancel={onCancelDownload}
        onDelete={onDeleteDownload}
        onUpdateOptions={onUpdateDownloadOptions}
        onVerifyChecksum={onVerifyDownloadChecksum}
        onOpenFile={onOpenFile}
        onRevealInExplorer={onRevealInExplorer}
        onMove={onMoveDownload}
        onRename={onRenameDownload}
      />
    );
  }

  return (
    <div
      className={clsx("relative flex h-full flex-col bg-client", dragActive && "drag-active")}
      onDragOver={(event) => {
        event.preventDefault();
        if (!dragActive) setDragActive(true);
      }}
      onDragLeave={() => setDragActive(false)}
      onDrop={handleDrop}
    >
      <header className="downloads-heading">
        <div>
          <p className="page-eyebrow">Transfer workspace</p>
          <h1>Downloads</h1>
        </div>
        <div className="queue-snapshot" aria-label="Queue summary">
          <span><strong className="tabular">{summary.active}</strong> active</span>
          <span><strong className="tabular">{summary.completed}</strong> complete</span>
          <span><strong className="tabular">{summary.failed}</strong> failed</span>
        </div>
      </header>
      <div className="download-toolbar">
        <div className="filter-chip" aria-label="Download filters">
          {filters.map((item) => (
            <button
              key={item.id}
              type="button"
              onClick={() => startTransition(() => setFilter(item.id))}
              className={filter === item.id ? "active" : ""}
            >
              {item.label}
              <span className="chip-count">{filterCounts[item.id]}</span>
            </button>
          ))}
        </div>

        <label className="download-search">
          <span aria-hidden="true">
            <svg width="14" height="14" viewBox="0 0 14 14" fill="none" aria-hidden="true">
              <circle cx="5.5" cy="5.5" r="4" stroke="currentColor" strokeWidth="1.5"/>
              <line x1="8.7" y1="8.7" x2="13" y2="13" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round"/>
            </svg>
          </span>
          <input
            ref={searchRef}
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            placeholder="Name, URL, path, or error"
            aria-label="Search downloads"
            aria-keyshortcuts="Control+f"
          />
        </label>

        <label className="download-sort">
          <span className="sr-only">Sort downloads</span>
          <select
            value={sort}
            onChange={(event) => startTransition(() => setSort(event.target.value as SortId))}
            aria-label="Sort downloads"
          >
            {sortOptions.map((option) => (
              <option key={option.id} value={option.id}>{option.label}</option>
            ))}
          </select>
        </label>

        {sourceOptions.length > 1 ? (
          <label className="download-sort download-source-filter">
            <span className="sr-only">Filter downloads by source</span>
            <select
              value={activeSource}
              onChange={(event) => startTransition(() => setSource(event.target.value))}
              aria-label="Filter downloads by source"
            >
              <option value="all">All sources ({downloads.length})</option>
              {sourceOptions.map((option) => (
                <option key={option.name} value={option.name}>
                  {option.name} ({option.count})
                </option>
              ))}
            </select>
          </label>
        ) : null}

        {typeOptions.length > 1 ? (
          <label className="download-sort download-type-filter">
            <span className="sr-only">Filter downloads by file type</span>
            <select
              value={activeType}
              onChange={(event) => setTypeFilter(event.target.value)}
              aria-label="Filter downloads by file type"
            >
              <option value="all">All types ({downloads.length})</option>
              {typeOptions.map((option) => (
                <option key={option.name} value={option.name}>
                  {option.name} ({option.count})
                </option>
              ))}
            </select>
          </label>
        ) : null}

        {(search || filter !== "all" || activeSource !== "all" || activeType !== "all") && (
          <button
            type="button"
            className="toolbar-btn"
            onClick={() => {
              setSearch("");
              setFilter("all");
              setSource("all");
              setTypeFilter("all");
            }}
          >
            Reset filters
          </button>
        )}

        <div className="toolbar-cluster">
          {hasActive && (
            <button type="button" onClick={onPauseAll} className="toolbar-btn">
              Pause all
            </button>
          )}
          {hasPaused && (
            <button type="button" onClick={onResumeAll} className="toolbar-btn">
              Resume all
            </button>
          )}
          {hasFailed && (
            <button type="button" onClick={onRetryFailed} className="toolbar-btn">
              Retry failed
            </button>
          )}

          <div className="more-menu" ref={menuRef}>
            <button
              type="button"
              className="toolbar-btn"
              onClick={() => setMenuOpen((open) => !open)}
              aria-haspopup="menu"
              aria-expanded={menuOpen}
              aria-label="More actions"
            >
              More
              <span aria-hidden="true" className="more-caret">▾</span>
            </button>
            {menuOpen && (
              <div className="more-menu-panel" role="menu">
                <button type="button" role="menuitem" onClick={() => { setMenuOpen(false); importInputRef.current?.click(); }}>
                  Import URLs…
                </button>
                <button
                  type="button"
                  role="menuitem"
                  onClick={() => {
                    setMenuOpen(false);
                    exportFile("orangedl-history.json", "application/json", JSON.stringify(downloads, null, 2));
                  }}
                >
                  Export JSON
                </button>
                <button
                  type="button"
                  role="menuitem"
                  onClick={() => {
                    setMenuOpen(false);
                    exportFile("orangedl-history.csv", "text/csv", historyCsv(downloads));
                  }}
                >
                  Export CSV
                </button>
                <button
                  type="button"
                  role="menuitem"
                  onClick={() => {
                    setMenuOpen(false);
                    exportFile(
                      "orangedl-urls.txt",
                      "text/plain",
                      downloads.map((download) => download.url).join("\n"),
                    );
                  }}
                >
                  Export URL list
                </button>
                <button
                  type="button"
                  role="menuitemcheckbox"
                  aria-checked={compact}
                  onClick={() => setCompact((value) => !value)}
                >
                  {compact ? "Use comfortable rows" : "Use compact rows"}
                </button>
                <div className="more-menu-separator" role="separator" />
                {hasCompleted && (
                  <button type="button" role="menuitem" onClick={() => {
                    setMenuOpen(false);
                    if (window.confirm("Remove all completed downloads from history? Downloaded files stay on disk.")) onClearCompleted();
                  }}>
                    Clear completed
                  </button>
                )}
                {hasCancelled && (
                  <button type="button" role="menuitem" onClick={() => {
                    setMenuOpen(false);
                    if (window.confirm("Remove all cancelled downloads from history?")) onClearCancelled();
                  }}>
                    Clear cancelled
                  </button>
                )}
                {hasFailed && (
                  <button type="button" role="menuitem" onClick={() => {
                    setMenuOpen(false);
                    if (window.confirm("Remove all failed downloads from history?")) onClearFailed();
                  }}>
                    Clear failed
                  </button>
                )}
                <button type="button" role="menuitem" onClick={() => { setMenuOpen(false); onCleanupHistory(); }}>
                  Cleanup history
                </button>
              </div>
            )}
          </div>

          <button
            type="button"
            onClick={() => { setDraftUrl(""); setModalOpen(true); }}
            className="add-download-button"
            aria-keyshortcuts="Control+n"
          >
            <span aria-hidden="true">+</span>
            Add download
          </button>
        </div>

        <input
          ref={importInputRef}
          type="file"
          accept=".txt,.json,text/plain,application/json"
          className="sr-only"
          onChange={(event) => {
            const file = event.target.files?.[0];
            if (file) void handleImportFile(file);
            event.target.value = "";
          }}
        />
      </div>

      {selectedIds.size > 0 ? (
        <div className="selection-toolbar" role="toolbar" aria-label="Selected download actions">
          <span>{selectedIds.size} selected</span>
          <button type="button" onClick={() => runSelectionAction(onPauseDownloads)}>Pause</button>
          <button type="button" onClick={() => runSelectionAction(onResumeDownloads)}>Resume</button>
          <button type="button" onClick={() => runSelectionAction(onCancelDownloads)}>Cancel</button>
          <button
            type="button"
            onClick={() => {
              if (window.confirm(`Remove ${selectedIds.size} selected download${selectedIds.size === 1 ? "" : "s"} from history?`)) {
                runSelectionAction(onDeleteDownloads);
              }
            }}
          >
            Remove
          </button>
          <button
            type="button"
            onClick={() => void navigator.clipboard.writeText(selectedUrls.join("\n"))}
          >
            Copy URLs
          </button>
          <button type="button" onClick={clearSelection}>Clear selection</button>
        </div>
      ) : null}

      {!online || loadError ? (
        <div className="download-state-strip" role="status">
          {!online ? <span>Network unavailable. Active transfers will resume when the connection returns.</span> : null}
          {loadError ? (
            <span className="load-error-state">
              Could not load downloads. {loadError}
              <button type="button" onClick={() => void onRefresh()}>Retry</button>
            </span>
          ) : null}
        </div>
      ) : null}

      <div ref={tableRef} className={clsx("download-table min-h-0 flex-1 overflow-auto", compact && "is-compact")}>
        <div className="download-table-header">
          <span>
            <input
              type="checkbox"
              className="download-select"
              checked={visibleDownloads.length > 0 && visibleDownloads.every((download) => selectedIds.has(download.id))}
              onChange={(event) => {
                setSelectedIds((current) => {
                  const next = new Set(current);
                  for (const download of visibleDownloads) {
                    if (event.target.checked) next.add(download.id);
                    else next.delete(download.id);
                  }
                  return next;
                });
              }}
              aria-label="Select visible downloads"
            />
            <button type="button" className={clsx("download-header-sort", sort === "name" && "active")} onClick={() => setSort("name")}>Name</button>
          </span>
          <button type="button" className={clsx("download-header-sort", sort === "size" && "active")} onClick={() => setSort("size")}>Size</button>
          <button type="button" className={clsx("download-header-sort", sort === "progress" && "active")} onClick={() => setSort("progress")}>Progress</button>
          <span>Speed</span>
          <button
            type="button"
            className={clsx("download-header-sort", (sort === "newest" || sort === "oldest") && "active")}
            onClick={() => setSort((current) => current === "oldest" ? "newest" : "oldest")}
          >
            Added {sort === "oldest" ? "↑" : sort === "newest" ? "↓" : ""}
          </button>
          <span>Actions</span>
        </div>

        {loading ? (
          <div className="download-skeleton">
            {Array.from({ length: 8 }, (_, index) => (
              <div key={index} className="skeleton-row" />
            ))}
          </div>
        ) : visibleDownloads.length > 0 ? (
          <div
            className={clsx("download-table-body", useVirtualRows && "is-virtual")}
            style={useVirtualRows ? { height: `${rowVirtualizer.getTotalSize()}px` } : undefined}
          >
            {useVirtualRows
              ? rowVirtualizer.getVirtualItems().map((virtualRow) => {
                  const download = visibleDownloads[virtualRow.index];
                  return (
                    <div
                      key={virtualRow.key}
                      data-index={virtualRow.index}
                      ref={rowVirtualizer.measureElement}
                      style={{
                        position: "absolute",
                        top: 0,
                        left: 0,
                        width: "100%",
                        boxSizing: "border-box",
                        paddingBottom: rowGap,
                        transform: `translateY(${virtualRow.start - rowVirtualizer.options.scrollMargin}px)`,
                      }}
                    >
                      {renderDownloadCard(download)}
                    </div>
                  );
                })
              : visibleDownloads.map(renderDownloadCard)}
          </div>
        ) : (
          <button type="button" onClick={() => setModalOpen(true)} className="empty-download-state">
            <div>
              <span className="empty-state-icon">+</span>
              <p className="empty-state-title">
                {downloads.length === 0 ? "Your queue is ready" : "No downloads match this view"}
              </p>
              <p className="empty-state-sub">
                {downloads.length === 0
                  ? "Add a direct link, paste a media URL, or drop a text file here."
                  : "Try another filter or clear the search."}
              </p>
            </div>
          </button>
        )}
      </div>

      <footer className="download-statusbar">
        <div className="flex items-center gap-2">
          <span className="statusbar-label">Total speed</span>
          <span className="speed-pill">{formatSpeed(totalSpeed)}</span>
          {speedHistory.length > 1 ? (
            <svg className="speed-sparkline" viewBox="0 0 120 28" role="img" aria-label={`Recent total speed, peak ${formatSpeed(speedPeak)}`}>
              <polyline points={speedPoints} />
            </svg>
          ) : null}
        </div>
        {summary.active > 0 && queueMetrics.aggregateProgress.percent != null ? (
          <div
            className="queue-progress-summary"
            aria-label={`Queue progress ${queueMetrics.aggregateProgress.percent} percent, ${formatBytes(queueMetrics.aggregateProgress.downloadedBytes)} of ${formatBytes(queueMetrics.aggregateProgress.totalBytes)}`}
          >
            <span
              className="queue-progress-track"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={queueMetrics.aggregateProgress.percent}
            >
              <span style={{ width: `${queueMetrics.aggregateProgress.percent}%` }} />
            </span>
            <span className="statusbar-label truncate">
              {queueMetrics.aggregateProgress.percent}% · {formatBytes(queueMetrics.aggregateProgress.downloadedBytes)} of {formatBytes(queueMetrics.aggregateProgress.totalBytes)}
              {queueMetrics.aggregateProgress.unknownSizeCount > 0 ? ` · ${queueMetrics.aggregateProgress.unknownSizeCount} unknown` : ""}
            </span>
          </div>
        ) : (
          <div className="statusbar-label truncate">
            {summary.active > 0 ? `${summary.active} active · sizes pending` : `${summary.completed} completed`}
          </div>
        )}
      </footer>

      {dragActive ? (
        <div className="drag-overlay-backdrop pointer-events-none absolute inset-0 z-20 grid place-items-center">
          <div className="drag-overlay">Drop URL to add download</div>
        </div>
      ) : null}

      {shortcutsOpen && (
        <div className="modal-backdrop fixed inset-0 z-40 grid place-items-center px-4" onClick={() => setShortcutsOpen(false)}>
          <div className="modal-panel w-full max-w-md animate-panel-in" role="dialog" aria-modal="true" aria-labelledby="shortcuts-title" onClick={(event) => event.stopPropagation()}>
            <p className="modal-eyebrow">Keyboard</p>
            <h2 id="shortcuts-title" className="modal-title">Shortcuts</h2>
            <dl className="mt-4 space-y-2 text-sm">
              <div className="flex justify-between gap-4"><dt>New download</dt><dd className="font-mono">Ctrl/⌘ N</dd></div>
              <div className="flex justify-between gap-4"><dt>Search</dt><dd className="font-mono">Ctrl/⌘ F</dd></div>
              <div className="flex justify-between gap-4"><dt>Settings</dt><dd className="font-mono">Ctrl/⌘ ,</dd></div>
              <div className="flex justify-between gap-4"><dt>Close dialogs</dt><dd className="font-mono">Esc</dd></div>
              <div className="flex justify-between gap-4"><dt>This help</dt><dd className="font-mono">?</dd></div>
            </dl>
            <button type="button" className="button-cta mt-5 w-full" onClick={() => setShortcutsOpen(false)}>Close</button>
          </div>
        </div>
      )}

      <AddDownloadModal
        open={modalOpen}
        initialUrl={draftUrl}
        defaultDirectory={settings.defaultDownloadDirectory}
        defaultSpeedLimitBps={settings.defaultSpeedLimitBps}
        existingUrls={existingDownloadUrls}
        onClose={closeAddModal}
        onSubmit={onStartDownloads}
        onVideoUrl={openVideoModal}
      />
      <VideoDownloadModal
        open={videoModalOpen}
        url={videoModalUrl}
        defaultDirectory={settings.defaultDownloadDirectory}
        defaultQuality={settings.defaultVideoQuality}
        onClose={closeVideoModal}
        onSubmit={onStartVideoDownload}
      />
    </div>
  );
}
