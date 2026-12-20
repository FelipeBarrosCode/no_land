import { invoke } from "@tauri-apps/api/core";

export interface Step {
  id: string;
  revision: number;
  name: string;
  description: string;
  script: string;
  interpreter: "bash" | "sh" | "python";
  enabled: boolean;
  kvm: boolean;
  docker: boolean;
  root: boolean;
  timeout: number;
  retries: number;
  stopOnError: boolean;
}
export interface Queue {
  enabled: boolean;
  revision: number;
  steps: Step[];
  retentionDays: number;
}
export interface Attempt {
  id: string;
  name: string;
  position: number;
  revision: number;
  root: boolean;
  interpreter: string;
  started: number;
  finished: number | null;
  status: string;
  exitCode: number | null;
  line: number | null;
  category: string;
  message: string;
}
export interface Run {
  id: string;
  instance: number;
  backend: string;
  user: string;
  created: number;
  origin: string;
  status: string;
  validate: boolean;
  steps: string[];
  attempts: Attempt[];
}
export function setup<T>(action: string, args: Record<string, unknown> = {}) {
  return invoke<T>("custom_setup", { action, args });
}
export function newStep(
  name = "",
  script = "set -euo pipefail\n\n",
  interpreter: Step["interpreter"] = "bash",
): Step {
  return {
    id: crypto.randomUUID(),
    revision: 0,
    name,
    description: "",
    script,
    interpreter,
    enabled: true,
    kvm: true,
    docker: true,
    root: false,
    timeout: 900,
    retries: 0,
    stopOnError: false,
  };
}

export function download(name: string, data: BlobPart) {
  const url = URL.createObjectURL(
    new Blob([data], { type: "application/octet-stream" }),
  );
  const link = document.createElement("a");
  link.download = name;
  link.href = url;
  link.click();
  window.setTimeout(() => URL.revokeObjectURL(url), 30000);
}
const header = new TextEncoder().encode("NOLAND-SETUP-1");
async function key(password: string, salt: Uint8Array<ArrayBuffer>) {
  if (password.length < 12)
    throw Error("Use a passphrase with at least 12 characters.");
  const material = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(password),
    "PBKDF2",
    false,
    ["deriveKey"],
  );
  return crypto.subtle.deriveKey(
    { name: "PBKDF2", salt, iterations: 600000, hash: "SHA-256" },
    material,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"],
  );
}
export async function backup(queue: Queue, password: string) {
  const salt = crypto.getRandomValues(new Uint8Array(16));
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const encrypted = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv, additionalData: header },
    await key(password, salt),
    new TextEncoder().encode(JSON.stringify(queue)),
  );
  download("custom-setup.noland", new Blob([header, salt, iv, encrypted]));
}
export async function restore(file: File, password: string): Promise<Queue> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  const n = header.length;
  if (!header.every((v, i) => bytes[i] === v))
    throw Error("Not a No Land setup backup.");
  const data = await crypto.subtle
    .decrypt(
      {
        name: "AES-GCM",
        iv: bytes.slice(n + 16, n + 28),
        additionalData: header,
      },
      await key(password, bytes.slice(n, n + 16)),
      bytes.slice(n + 28),
    )
    .catch(() => {
      throw Error("Incorrect passphrase or damaged backup.");
    });
  return JSON.parse(new TextDecoder().decode(data));
}
