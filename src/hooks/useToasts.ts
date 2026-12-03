// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import { useCallback, useEffect, useRef, useState } from "react";

export type ToastKind = "success" | "error" | "info";

export interface Toast {
  id: string;
  title: string;
  message?: string;
  kind: ToastKind;
  fading?: boolean;
}

export function useToasts() {
  const [toasts, setToasts] = useState<Toast[]>([]);
  const timersRef = useRef(new Map<string, { fade: number; remove: number }>());

  useEffect(() => {
    const timers = timersRef.current;
    return () => {
      for (const timer of timers.values()) {
        window.clearTimeout(timer.fade);
        window.clearTimeout(timer.remove);
      }
      timers.clear();
    };
  }, []);

  const removeToast = useCallback((id: string) => {
    const timers = timersRef.current.get(id);
    if (timers) {
      window.clearTimeout(timers.fade);
      window.clearTimeout(timers.remove);
      timersRef.current.delete(id);
    }
    setToasts((current) => {
      if (!current.some((toast) => toast.id === id)) return current;
      return current.filter((toast) => toast.id !== id);
    });
  }, []);

  const pushToast = useCallback(
    (toast: Omit<Toast, "id" | "fading">) => {
      const id = crypto.randomUUID();
      setToasts((current) => [...current.slice(-4), { ...toast, id }]);
      const fade = window.setTimeout(() => {
        setToasts((current) => {
          let changed = false;
          const next = current.map((toast) => {
            if (toast.id !== id) return toast;
            changed = true;
            return { ...toast, fading: true };
          });
          return changed ? next : current;
        });
      }, 4200);
      const remove = window.setTimeout(() => {
        timersRef.current.delete(id);
        removeToast(id);
      }, 4400);
      timersRef.current.set(id, { fade, remove });
    },
    [removeToast],
  );

  return { toasts, pushToast, removeToast };
}
