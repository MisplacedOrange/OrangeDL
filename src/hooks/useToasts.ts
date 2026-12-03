// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

import { useCallback, useState } from "react";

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

  const removeToast = useCallback((id: string) => {
    setToasts((current) => {
      if (!current.some((toast) => toast.id === id)) return current;
      return current.filter((toast) => toast.id !== id);
    });
  }, []);

  const pushToast = useCallback(
    (toast: Omit<Toast, "id" | "fading">) => {
      const id = crypto.randomUUID();
      setToasts((current) => [...current.slice(-4), { ...toast, id }]);
      window.setTimeout(() => {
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
      window.setTimeout(() => removeToast(id), 4400);
    },
    [removeToast],
  );

  return { toasts, pushToast, removeToast };
}
