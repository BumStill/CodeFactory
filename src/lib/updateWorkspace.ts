// SPDX-License-Identifier: Apache-2.0
import type { DraftSession } from "../stores/chat";

interface Input {
  text: string;
  attachments: { id: string; path: string; name: string; sizeBytes: number }[];
  secret?: boolean;
  uploading?: boolean;
}
interface Snapshot {
  version: string;
  build: string;
  saved: number;
  id: string;
  model: string;
  draft: DraftSession | null;
  input?: Input;
  scrollTop?: number;
}
interface Envelope {
  key: CryptoKey;
  iv: Uint8Array<ArrayBuffer>;
  ciphertext: ArrayBuffer;
}
const marker = "cf.updater.checkpoint";
let editor: { id: string; read: () => Input } | null = null;
let restored: Snapshot | undefined;
let cached: {id: string; input: Input} | undefined;
const scrollArea = () => document.querySelector<HTMLElement>("[data-conversation-scroll]");

export function protectInput(input: { anonymous?: boolean; secret?: boolean; uploading?: boolean }) {
  if (input.anonymous || input.secret || input.uploading) throw new Error("unsafe update checkpoint");
}

export function matchesReceipt(snapshot: Pick<Snapshot,"build"|"version"|"saved">,
  receipt?: { state: string; target_build: string; target_version: string } | null) {
  const age = Date.now() - snapshot.saved;
  return age >= 0 && age < 86400000 && receipt?.state === "applied" &&
    receipt.target_build === snapshot.build && receipt.target_version === snapshot.version;
}

// The workspace unmounts while Settings is open. Retain the current composer only in memory.
export function registerUpdateEditor(id: string, read: () => Input) {
  const entry = { id, read };
  editor = entry;
  cached = undefined;
  return () => {
    if (editor !== entry) return;
    const input = read();
    if (!input.secret) cached = { id, input };
    editor = null;
  };
}

export function updateInput(id?: string | null) {
  if (!id) return;
  if (restored?.id === id) return restored.input;
  if (cached?.id === id) return cached.input;
}

// Store one short-lived, encrypted checkpoint in the webview profile. The
// non-exportable key never goes through localStorage, IPC logs or a model.
async function storage(mode: "get" | "put" | "remove", value?: Envelope): Promise<Envelope | undefined> {
  const db = await new Promise<IDBDatabase>((resolve,reject) => {
    const request = indexedDB.open("beike-update-workspace",1);
    request.onupgradeneeded = () => request.result.createObjectStore("snapshot");
    request.onerror = () => reject(request.error);
    request.onsuccess = () => resolve(request.result);
  });
  try {
    return await new Promise((resolve,reject) => {
      const tx = db.transaction("snapshot",mode === "get" ? "readonly" : "readwrite");
      const store = tx.objectStore("snapshot");
      const request = mode === "put" ? store.put(value,1) : mode === "remove" ? store.delete(1) : store.get(1);
      tx.oncomplete = () => resolve(mode === "get" ? request.result : undefined);
      tx.onabort = () => reject(tx.error);
    });
  } finally { db.close(); }
}

async function decode() {
  const envelope = await storage("get");
  if (!envelope) return;
  const { key, iv, ciphertext } = envelope;
  const bytes = await crypto.subtle.decrypt({name:"AES-GCM",iv},key,ciphertext);
  return JSON.parse(new TextDecoder().decode(bytes)) as Snapshot;
}

export async function discardUpdateWorkspace() {
  window.localStorage.removeItem(marker);
  await storage("remove");
}

export async function saveUpdateWorkspace(version: string, build: string) {
  if (!editor && !cached) return;
  const { useChatStore } = await import("../stores/chat");
  const snapshot = () => {
    const {draftSession: draft,activeSession: active,activeModel:model,_draftMaterialization} = useChatStore.getState();
    const id = draft?.id ?? active?.id;
    if (!id || _draftMaterialization) throw new Error("workspace changing");
    const input = editor?.id === id ? editor.read() : cached?.id === id ? cached.input : undefined;
    protectInput({...input, anonymous:draft?.anonymous || active?.kind === "anonymous"});
    return JSON.stringify({version,build,id,model,draft,input,scrollTop:scrollArea()?.scrollTop});
  };
  const before = snapshot();
  const plaintext = JSON.stringify({...JSON.parse(before), saved:Date.now()});
  const key = await crypto.subtle.generateKey({name:"AES-GCM",length:256},false,["encrypt","decrypt"]);
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const ciphertext = await crypto.subtle.encrypt({name:"AES-GCM",iv},key,new TextEncoder().encode(plaintext));
  await storage("put",{key,iv,ciphertext});
  if (JSON.stringify(await decode()) !== plaintext || snapshot() !== before) {
    await discardUpdateWorkspace();
    throw new Error("workspace changed before restart");
  }
  window.localStorage.setItem(marker,"1");
}

export async function pendingWorkspace() {
  if (!window.localStorage?.getItem(marker)) return;
  const {useUpdaterStore} = await import("../stores/updater");
  await useUpdaterStore.getState().initialize();
  const {lastInstall,currentVersion}=useUpdaterStore.getState();
  const checkpoint = await decode();
  if (!checkpoint || checkpoint.version !== currentVersion || !matchesReceipt(checkpoint,lastInstall)) {
    if (!checkpoint || Date.now()-checkpoint.saved>=86400000) await discardUpdateWorkspace();
    return;
  }
  return checkpoint;
}

export function stageWorkspace(checkpoint: Snapshot) { restored=checkpoint; }
export function finishWorkspaceRestore(id: string) {
  if (!restored || id !== restored.id) return;
  const {scrollTop} = restored;
  restored=undefined;
  if (scrollTop != null) requestAnimationFrame(()=>{
    const area=scrollArea();
    if (area && editor?.id === id) area.scrollTop=scrollTop;
  });
  window.dispatchEvent(new Event("beike:update-restored"));
  void discardUpdateWorkspace().catch(()=>{});
}
