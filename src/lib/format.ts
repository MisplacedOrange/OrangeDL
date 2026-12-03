// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import type { Download, DownloadStatus } from "./types";

const BYTE_UNITS = ["B", "KiB", "MiB", "GiB", "TiB"];

function byteParts(value: number): [string, string] {
  const index = Math.min(Math.floor(Math.log(value) / Math.log(1024)), BYTE_UNITS.length - 1);
  const scaled = value / 1024 ** index;
  return [scaled >= 10 || index === 0 ? scaled.toFixed(0) : scaled.toFixed(1), BYTE_UNITS[index]];
}

export function formatBytes(value?: number | null): string {
  if (!value || value <= 0) {
    return "0 B";
  }

  let index = 0;
  let scaled = value;
  while (scaled >= 1024 && index < BYTE_UNITS.length - 1) {
    scaled /= 1024;
    index += 1;
  }
  return `${scaled >= 10 || index === 0 ? scaled.toFixed(0) : scaled.toFixed(1)} ${BYTE_UNITS[index]}`;
}

export function formatSpeed(value?: number | null): string {
  if (!value || value <= 0) {
    return "0 B/s";
  }

  const [amount, unit] = byteParts(value);
  return `${amount} ${unit}/s`;
}

export function formatEta(value?: number | null): string {
  if (!value || value <= 0) {
    return "--";
  }

  const hours = Math.floor(value / 3600);
  const minutes = Math.floor((value % 3600) / 60);
  const seconds = value % 60;

  if (hours > 0) {
    return `${hours}h ${minutes}m`;
  }

  if (minutes > 0) {
    return `${minutes}m ${seconds}s`;
  }

  return `${seconds}s`;
}

const STATUS_LABELS: Record<DownloadStatus, string> = {
  queued: "Queued", downloading: "Downloading", paused: "Paused", completed: "Completed", failed: "Failed", cancelled: "Cancelled",
};

export function statusLabel(status: DownloadStatus): string {
  return STATUS_LABELS[status];
}

export function progressValue(download: Download): number {
  if (download.status === "completed") {
    return 100;
  }

  return Math.max(0, Math.min(100, download.progress || 0));
}
