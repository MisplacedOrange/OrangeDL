// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ToastKind } from "./useToasts";
import {
  onDeepLinkUrl,
  onDownloadFinished,
  onDownloadProgress,
  onDownloadStatus,
  onTrayAddDownload,
  orangeApi,
} from "../lib/tauri";
import type {
  AppSettings,
  ChecksumResult,
  Download,
  DownloadProgress,
  DownloadSummary,
  StartDownloadRequest,
  StartVideoDownloadRequest,
  UpdateDownloadOptionsRequest,
} from "../lib/types";

type PushToast = (toast: { title: string; message?: string; kind: ToastKind }) => void;

// --- Helpers -----------------------------------------------------------------

const createdAtSortCache = new Map<string, number>();

function createdAtSortMillis(download: Download): number {
  const cached = createdAtSortCache.get(download.id);
  if (cached !== undefined) return cached;

  const parsed = Date.parse(download.createdAt);
  const value = Number.isNaN(parsed) ? 0 : parsed;
  if (createdAtSortCache.size >= 4096) createdAtSortCache.clear();
  createdAtSortCache.set(download.id, value);
  return value;
}

function sortDownloads(downloads: Download[]) {
  const createdAtMillis = new Map(
    downloads.map((download) => [download.id, Date.parse(download.createdAt)]),
  );
  return [...downloads].sort((a, b) => {
    const activeA = a.status === "downloading" || a.status === "queued";
    const activeB = b.status === "downloading" || b.status === "queued";

    if (activeA !== activeB) {
      return activeA ? -1 : 1;
    }

    return (createdAtMillis.get(b.id) ?? 0) - (createdAtMillis.get(a.id) ?? 0);
  });
}


function sameDownload(left: Download, right: Download): boolean {
  return left.id === right.id &&
    left.url === right.url &&
    left.fileName === right.fileName &&
    left.destination === right.destination &&
    left.tempPath === right.tempPath &&
    left.totalBytes === right.totalBytes &&
    left.downloadedBytes === right.downloadedBytes &&
    left.progress === right.progress &&
    left.speedBps === right.speedBps &&
    left.etaSeconds === right.etaSeconds &&
    left.status === right.status &&
    left.error === right.error &&
    left.createdAt === right.createdAt &&
    left.updatedAt === right.updatedAt &&
    left.speedLimitBps === right.speedLimitBps &&
    left.retryCount === right.retryCount &&
    left.maxRetries === right.maxRetries &&
    left.checksumSha256 === right.checksumSha256;
}

const DEFAULT_SETTINGS: AppSettings = {
  defaultDownloadDirectory: "",
  defaultSpeedLimitBps: null,
  globalSpeedLimitBps: null,
  proxyUrl: null,
  maxConcurrentDownloads: 3,
  segmentConnections: 32,
  defaultMaxRetries: 3,
  autoResumeInterruptedDownloads: false,
  downloadScheduleEnabled: false,
  downloadScheduleStartMinute: null,
  downloadScheduleEndMinute: null,
  closeToTray: true,
  notificationsEnabled: true,
  notificationSound: false,
  backgroundUpdateNotifications: false,
  autoOpenFolderOnCompletion: false,
  categorizeDownloadsByType: false,
  historyRetentionDays: null,
  historyMaxRows: null,
  firstRunCompleted: false,
  defaultVideoQuality: "best",
  theme: "creamsicle",
};

// --- Hook --------------------------------------------------------------------

export function useDownloads(pushToast: PushToast) {
  // --- State -----------------------------------------------------------------

  const [openAddModal, setOpenAddModal] = useState(false);
  const [addModalInitialUrl, setAddModalInitialUrl] = useState("");
  const [downloads, setDownloads] = useState<Download[]>([]);
  const [settings, setSettings] = useState<AppSettings>(DEFAULT_SETTINGS);
  const settingsRef = useRef(settings);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState("");

  // --- Core helpers ----------------------------------------------------------

  const upsertDownloads = useCallback((incoming: Download[]) => {
    if (incoming.length === 0) return;

    setDownloads((current) => {
      const indexById = new Map(current.map((item, index) => [item.id, index]));
      let next: Download[] | null = null;
      let needsSort = false;

      for (const download of incoming) {
        const index = indexById.get(download.id);
        next ??= [...current];

        if (index === undefined) {
          indexById.set(download.id, next.length);
          next.push(download);
          needsSort = true;
          continue;
        }

        const previous = next[index];
        next[index] = download;
        needsSort ||=
          previous.status !== download.status || previous.createdAt !== download.createdAt;
      }

      if (!next) return current;
      return needsSort ? sortDownloads(next) : next;
    });
  }, []);

  const upsertDownload = useCallback(
    (download: Download) => upsertDownloads([download]),
    [upsertDownloads],
  );

  const applyDownloadProgress = useCallback((updates: DownloadProgress[]) => {
    setDownloads((current) => {
      let next: Download[] | null = null;
      const indexById = new Map(current.map((item, index) => [item.id, index]));

      for (const progress of updates) {
        const rows = next ?? current;
        const index = indexById.get(progress.id);
        if (index === undefined) continue;

        const previous = rows[index];
        if (
          previous.totalBytes === progress.totalBytes &&
          previous.downloadedBytes === progress.downloadedBytes &&
          previous.progress === progress.progress &&
          previous.speedBps === progress.speedBps &&
          previous.etaSeconds === progress.etaSeconds &&
          previous.status === progress.status &&
          previous.updatedAt === progress.updatedAt
        ) {
          continue;
        }

        next ??= [...current];
        next[index] = {
          ...previous,
          totalBytes: progress.totalBytes,
          downloadedBytes: progress.downloadedBytes,
          progress: progress.progress,
          speedBps: progress.speedBps,
          etaSeconds: progress.etaSeconds,
          status: progress.status,
          updatedAt: progress.updatedAt,
        };
      }

      return next ?? current;
    });
  }, []);

  const removeDownloads = useCallback((ids: string[]) => {
    const idSet = new Set(ids);
    setDownloads((current) => {
      if (!current.some((download) => idSet.has(download.id))) return current;
      return current.filter((download) => !idSet.has(download.id));
    });
  }, []);

  const refresh = useCallback(async () => {
    setLoading(true);
    setLoadError("");
    try {
      const [items, appSettings] = await Promise.all([
        orangeApi.listDownloads(),
        orangeApi.getSettings(),
      ]);
      setDownloads(sortDownloads(items));
      setSettings(appSettings);
    } catch (error) {
      setLoadError(String(error));
      pushToast({
        title: "Unable to load downloads",
        message: String(error),
        kind: "error",
      });
    } finally {
      setLoading(false);
    }
  }, [pushToast]);

  // --- Effects ---------------------------------------------------------------

  useEffect(() => {
    settingsRef.current = settings;
  }, [settings]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    let unlistenProgress: (() => void) | undefined;
    let unlistenFinished: (() => void) | undefined;
    let unlistenStatus: (() => void) | undefined;
    let disposed = false;

    void onDownloadProgress((download) => {
      if (Array.isArray(download)) applyDownloadProgress(download);
      else if ("url" in download) upsertDownload(download);
      else applyDownloadProgress([download]);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else unlistenProgress = unlisten;
    });

    void onDownloadFinished((download) => {
      upsertDownload(download);
      if (settingsRef.current.notificationSound && "AudioContext" in window) {
        try {
          const audio = new AudioContext();
          const oscillator = audio.createOscillator();
          const gain = audio.createGain();
          oscillator.frequency.value = 880;
          gain.gain.setValueAtTime(0.08, audio.currentTime);
          gain.gain.exponentialRampToValueAtTime(0.001, audio.currentTime + 0.25);
          oscillator.connect(gain).connect(audio.destination);
          oscillator.start();
          oscillator.stop(audio.currentTime + 0.25);
          window.setTimeout(() => void audio.close().catch(() => undefined), 300);
        } catch {
          // Browser audio policies can reject playback before user interaction.
        }
      }
      pushToast({
        title: "Download complete",
        message: download.fileName,
        kind: "success",
      });
    }).then((unlisten) => {
      if (disposed) unlisten();
      else unlistenFinished = unlisten;
    });

    void onDownloadStatus((download) => {
      upsertDownload(download);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else unlistenStatus = unlisten;
    });

    let unlistenTray: (() => void) | undefined;
    let unlistenDeepLink: (() => void) | undefined;

    void onTrayAddDownload(() => {
      setAddModalInitialUrl("");
      setOpenAddModal(true);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else unlistenTray = unlisten;
    });

    void onDeepLinkUrl((url) => {
      try {
        const parsed = new URL(url);
        if (parsed.protocol === "orangedl:") {
          const target = parsed.searchParams.get("url");
          if (target) {
            setAddModalInitialUrl(target);
            setOpenAddModal(true);
          }
        }
      } catch {
        // ignore malformed deep links
      }
    }).then((unlisten) => {
      if (disposed) unlisten();
      else unlistenDeepLink = unlisten;
    });

    return () => {
      disposed = true;
      unlistenProgress?.();
      unlistenFinished?.();
      unlistenStatus?.();
      unlistenTray?.();
      unlistenDeepLink?.();
    };
  }, [pushToast, upsertDownload]);

  // --- Derived state ---------------------------------------------------------

  const summary = useMemo<DownloadSummary>(() => {
    return downloads.reduce(
      (total, download) => {
        total.total += 1;
        if (download.status === "downloading" || download.status === "queued") {
          total.active += 1;
        }
        if (download.status === "completed") total.completed += 1;
        if (download.status === "failed") total.failed += 1;
        if (download.status === "downloading") total.totalSpeedBps += download.speedBps;
        return total;
      },
      { total: 0, active: 0, completed: 0, failed: 0, totalSpeedBps: 0 },
    );
  }, [downloads]);

  // --- Download actions ------------------------------------------------------

  const startDownloads = useCallback(
    async (requests: StartDownloadRequest[]) => {
      const results = await orangeApi.startDownloads(requests);
      const addedDownloads = results.flatMap((result) => (result.download ? [result.download] : []));
      const added = addedDownloads.length;
      const failed = results.length - added;
      if (addedDownloads.length > 0) {
        setDownloads((current) => {
          const currentIds = new Set(current.map((download) => download.id));
          const replacements = new Map(addedDownloads.map((download) => [download.id, download]));
          const merged = current.map((download) => replacements.get(download.id) ?? download);
          for (const download of addedDownloads) {
            if (!currentIds.has(download.id)) merged.push(download);
          }
          return sortDownloads(merged);
        });
      }
      upsertDownloads(addedDownloads);
      if (added > 0) {
        pushToast({
          title: added === 1 ? "Download added" : `${added} downloads added`,
          kind: "info",
        });
      }
      if (failed > 0) {
        pushToast({ title: `${failed} download${failed === 1 ? "" : "s"} failed to add`, kind: "error" });
      }
    },
    [pushToast],
  );

  const startVideoDownload = useCallback(
    async (request: StartVideoDownloadRequest) => {
      const download = await orangeApi.startVideoDownload(request);
      upsertDownload(download);
      pushToast({ title: "Video download queued", message: download.fileName, kind: "info" });
    },
    [pushToast, upsertDownload],
  );

  const pauseDownload = useCallback(
    async (id: string) => {
      const download = await orangeApi.pauseDownload(id);
      upsertDownload(download);
      pushToast({ title: "Paused", message: download.fileName, kind: "info" });
    },
    [pushToast, upsertDownload],
  );

  const resumeDownload = useCallback(
    async (id: string) => {
      const download = await orangeApi.resumeDownload(id);
      upsertDownload(download);
      pushToast({ title: "Resuming", message: download.fileName, kind: "info" });
    },
    [pushToast, upsertDownload],
  );

  const prioritizeDownload = useCallback(
    async (id: string) => {
      const download = await orangeApi.prioritizeDownload(id);
      upsertDownload(download);
      pushToast({ title: "Moved to front of queue", message: download.fileName, kind: "info" });
    },
    [pushToast, upsertDownload],
  );

  const cancelDownload = useCallback(
    async (id: string) => {
      const download = await orangeApi.cancelDownload(id);
      upsertDownload(download);
      pushToast({ title: "Cancelled", message: download.fileName, kind: "info" });
    },
    [pushToast, upsertDownload],
  );

  const deleteDownload = useCallback(
    async (id: string) => {
      await orangeApi.deleteDownload(id);
      setDownloads((current) => {
        if (!current.some((download) => download.id === id)) return current;
        return current.filter((download) => download.id !== id);
      });
      pushToast({ title: "Removed", kind: "success" });
    },
    [pushToast],
  );

  const pauseDownloads = useCallback(
    async (ids: string[]) => {
      const changed = await orangeApi.pauseDownloads(ids);
      if (changed.length > 0) await refresh();
      pushToast({ title: `Paused ${changed.length} download${changed.length === 1 ? "" : "s"}`, kind: "info" });
    },
    [pushToast, refresh],
  );

  const resumeDownloads = useCallback(
    async (ids: string[]) => {
      const changed = await orangeApi.resumeDownloads(ids);
      if (changed.length > 0) await refresh();
      pushToast({ title: `Resuming ${changed.length} download${changed.length === 1 ? "" : "s"}`, kind: "info" });
    },
    [pushToast, refresh],
  );

  const cancelDownloads = useCallback(
    async (ids: string[]) => {
      const changed = await orangeApi.cancelDownloads(ids);
      if (changed.length > 0) await refresh();
      pushToast({ title: `Cancelled ${changed.length} download${changed.length === 1 ? "" : "s"}`, kind: "info" });
    },
    [pushToast, refresh],
  );

  const deleteDownloads = useCallback(
    async (ids: string[]) => {
      const changed = await orangeApi.deleteDownloads(ids);
      if (changed.length > 0) removeDownloads(changed);
      pushToast({ title: `Removed ${changed.length} download${changed.length === 1 ? "" : "s"}`, kind: "success" });
    },
    [pushToast, removeDownloads],
  );

  const pauseAll = useCallback(async () => {
    const ids = await orangeApi.pauseAllDownloads();
    const idSet = new Set(ids);
    setDownloads((current) =>
      current.map((download) =>
        idSet.has(download.id)
          ? { ...download, status: "paused", speedBps: 0, etaSeconds: null }
          : download,
      ),
    );
    pushToast({ title: "All downloads paused", kind: "info" });
  }, [pushToast]);

  const resumeAll = useCallback(async () => {
    const ids = await orangeApi.resumeAllDownloads();
    const idSet = new Set(ids);
    setDownloads((current) =>
      current.map((download) =>
        idSet.has(download.id) ? { ...download, status: "queued" } : download,
      ),
    );
    pushToast({ title: "Resuming all downloads", kind: "info" });
  }, [pushToast]);

  const retryFailed = useCallback(async () => {
    const ids = await orangeApi.retryFailedDownloads();
    if (ids.length === 0) {
      pushToast({ title: "No failed downloads to retry", kind: "info" });
      return;
    }
    const idSet = new Set(ids);
    setDownloads((current) =>
      current.map((download) =>
        idSet.has(download.id)
          ? { ...download, status: "queued", error: null, retryCount: 0 }
          : download,
      ),
    );
    pushToast({ title: `Retrying ${ids.length} download${ids.length === 1 ? "" : "s"}`, kind: "info" });
  }, [pushToast]);

  const clearCompleted = useCallback(async () => {
    const ids = await orangeApi.clearCompletedDownloads();
    if (ids.length > 0) removeDownloads(ids);
    pushToast({ title: `Cleared ${ids.length} completed`, kind: "success" });
  }, [pushToast, removeDownloads]);

  const clearCancelled = useCallback(async () => {
    const ids = await orangeApi.clearCancelledDownloads();
    if (ids.length > 0) removeDownloads(ids);
    pushToast({ title: `Cleared ${ids.length} cancelled`, kind: "success" });
  }, [pushToast, removeDownloads]);

  const clearFailed = useCallback(async () => {
    const ids = await orangeApi.clearFailedDownloads();
    if (ids.length > 0) removeDownloads(ids);
    pushToast({ title: `Cleared ${ids.length} failed`, kind: "success" });
  }, [pushToast, removeDownloads]);

  const updateDownloadOptions = useCallback(
    async (request: UpdateDownloadOptionsRequest) => {
      const download = await orangeApi.updateDownloadOptions(request);
      upsertDownload(download);
      pushToast({ title: "Download options saved", message: download.fileName, kind: "success" });
    },
    [pushToast, upsertDownload],
  );

  const verifyDownloadChecksum = useCallback(
    async (id: string, expectedSha256?: string | null): Promise<ChecksumResult> => {
      const result = await orangeApi.verifyDownloadChecksum(id, expectedSha256 ?? null);
      if (result.expectedSha256 !== null) {
        setDownloads((current) =>
          current.map((download) =>
            download.id === id
              ? { ...download, checksumSha256: result.expectedSha256 }
              : download,
          ),
        );
      }
      if (result.matched === true) {
        pushToast({ title: "Checksum verified", kind: "success" });
      } else if (result.matched === false) {
        pushToast({ title: "Checksum mismatch", kind: "error" });
      } else {
        pushToast({ title: "Checksum computed", kind: "info" });
      }
      return result;
    },
    [pushToast],
  );

  const cleanupHistory = useCallback(async () => {
    const ids = await orangeApi.cleanupHistory();
    if (ids.length > 0) removeDownloads(ids);
    pushToast({ title: `History cleanup removed ${ids.length}`, kind: "success" });
  }, [pushToast, removeDownloads]);

  const clearOpenAddModal = useCallback(() => setOpenAddModal(false), []);

  const openFile = useCallback(
    async (id: string) => {
      try {
        await orangeApi.openFile(id);
      } catch (error) {
        pushToast({ title: "Could not open file", message: String(error), kind: "error" });
      }
    },
    [pushToast],
  );

  const revealInExplorer = useCallback(
    async (id: string) => {
      try {
        await orangeApi.revealInExplorer(id);
      } catch (error) {
        pushToast({ title: "Could not reveal file", message: String(error), kind: "error" });
      }
    },
    [pushToast],
  );

  const moveDownload = useCallback(
    async (id: string) => {
      const directory = await orangeApi.pickDirectory();
      if (!directory) return;
      const download = await orangeApi.moveDownload(id, directory);
      upsertDownload(download);
      pushToast({ title: "Moved", message: download.fileName, kind: "success" });
    },
    [pushToast, upsertDownload],
  );

  const renameDownload = useCallback(
    async (id: string, newName: string) => {
      const download = await orangeApi.renameDownload(id, newName);
      upsertDownload(download);
      pushToast({ title: "Renamed", message: download.fileName, kind: "success" });
    },
    [pushToast, upsertDownload],
  );

  // --- Settings actions ------------------------------------------------------

  const updateSettings = useCallback(
    async (request: AppSettings) => {
      const appSettings = await orangeApi.updateSettings(request);
      setSettings(appSettings);
      pushToast({ title: "Settings saved", kind: "success" });
    },
    [pushToast],
  );

  // --- Return ----------------------------------------------------------------

  return {
    downloads,
    summary,
    loading,
    loadError,
    settings,
    refresh,
    startDownloads,
    pauseDownload,
    resumeDownload,
    prioritizeDownload,
    cancelDownload,
    deleteDownload,
    pauseDownloads,
    resumeDownloads,
    cancelDownloads,
    deleteDownloads,
    openFile,
    revealInExplorer,
    moveDownload,
    renameDownload,
    pauseAll,
    resumeAll,
    retryFailed,
    clearCompleted,
    clearCancelled,
    clearFailed,
    updateSettings,
    updateDownloadOptions,
    verifyDownloadChecksum,
    cleanupHistory,
    startVideoDownload,
    openAddModal,
    addModalInitialUrl,
    clearOpenAddModal,
  };
}
