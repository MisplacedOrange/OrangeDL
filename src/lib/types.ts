// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

// --- Download ----------------------------------------------------------------

export type DownloadStatus =
  | "queued"
  | "downloading"
  | "paused"
  | "completed"
  | "failed"
  | "cancelled";

export interface Download {
  id: string;
  url: string;
  fileName: string;
  destination: string;
  tempPath: string;
  totalBytes: number | null;
  downloadedBytes: number;
  progress: number;
  speedBps: number;
  etaSeconds: number | null;
  status: DownloadStatus;
  error: string | null;
  createdAt: string;
  updatedAt: string;
  completedAt: string | null;
  queuedAt: string | null;
  nextRetryAt: string | null;
  speedLimitBps: number | null;
  retryCount: number;
  maxRetries: number;
  checksumSha256: string | null;
  customFileName: boolean;
}

export interface DownloadProgress {
  id: string;
  totalBytes: number | null;
  downloadedBytes: number;
  progress: number;
  speedBps: number;
  etaSeconds: number | null;
  status: DownloadStatus;
  updatedAt: string;
}

export interface DownloadSummary {
  total: number;
  active: number;
  completed: number;
  failed: number;
  totalSpeedBps: number;
}

export interface StartDownloadRequest {
  url: string;
  fileName?: string | null;
  directory?: string | null;
  speedLimitBps?: number | null;
  checksumSha256?: string | null;
  startPaused?: boolean | null;
}

export interface BatchStartDownloadResult {
  url: string;
  download: Download | null;
  error: string | null;
}

export interface UpdateDownloadOptionsRequest {
  id: string;
  speedLimitBps?: number | null;
  clearSpeedLimit?: boolean;
  maxRetries?: number | null;
}

export interface ChecksumResult {
  id: string;
  computedSha256: string;
  expectedSha256: string | null;
  matched: boolean | null;
}

// --- Settings ----------------------------------------------------------------

export interface AppSettings {
  defaultDownloadDirectory: string;
  defaultSpeedLimitBps: number | null;
  globalSpeedLimitBps: number | null;
  proxyUrl: string | null;
  maxConcurrentDownloads: number;
  segmentConnections: number;
  defaultMaxRetries: number;
  autoResumeInterruptedDownloads: boolean;
  downloadScheduleEnabled: boolean;
  downloadScheduleStartMinute: number | null;
  downloadScheduleEndMinute: number | null;
  closeToTray: boolean;
  notificationsEnabled: boolean;
  notificationSound: boolean;
  backgroundUpdateNotifications: boolean;
  autoOpenFolderOnCompletion: boolean;
  categorizeDownloadsByType: boolean;
  historyRetentionDays: number | null;
  historyMaxRows: number | null;
  firstRunCompleted: boolean;
  theme: string;
  defaultVideoQuality: string;
}

// --- Preflight & updates -----------------------------------------------------

export interface PreflightResult {
  url: string;
  fileName: string | null;
  contentLength: number | null;
  contentType: string | null;
  supportsRange: boolean;
  etag: string | null;
  lastModified: string | null;
}

export interface UpdateCheckResult {
  currentVersion: string;
  latestVersion: string | null;
  releaseUrl: string | null;
  updateAvailable: boolean;
  message: string;
}

// --- Video -------------------------------------------------------------------

export interface YtDlpStatus {
  found: boolean;
  path: string | null;
  version: string | null;
}

export interface VideoInfo {
  title: string;
  thumbnailUrl: string | null;
  durationSecs: number | null;
  uploader: string | null;
  webpageUrl: string;
  extractor: string;
}

export interface StartVideoDownloadRequest {
  url: string;
  quality: string;
  title: string;
  directory?: string | null;
}

export const VIDEO_QUALITY_OPTIONS = [
  { value: "best", label: "Best available" },
  { value: "1080p", label: "1080p" },
  { value: "720p", label: "720p" },
  { value: "480p", label: "480p" },
  { value: "360p", label: "360p" },
  { value: "audio", label: "Audio only" },
] as const;

// --- App ---------------------------------------------------------------------

export type PageId = "downloads" | "settings";
