// SPDX-License-Identifier: Apache-2.0
import { invoke } from '@tauri-apps/api/core';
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
const migrationAttempt = `${marker}.attempt`;
const legacyReceipt = `${marker}.receipt`;
const macWorkspace = () => /^Mac/.test(navigator.platform);
interface DeviceWorkspace {
  legacyRecovery?(receipt: string, deferred: boolean): Promise<"defer" | "requested" | null>;
  prepare(snapshot: Snapshot): Promise<string>;
  cancel(generation: string): Promise<void>;
  claim(receiptId: string): Promise<{generation:string; snapshot:Snapshot} | undefined>;
  ack(generation: string, session: string): Promise<void>;
}
function nativeWorkspace(): DeviceWorkspace | undefined {
  if (!macWorkspace() || !('__TAURI_INTERNALS__' in window)) return;
  let receipt: string | undefined;
  const call = <T>(op:string,data:unknown) => invoke<T>('update_workspace',{op,data});
  return {
    legacyRecovery: (receipt,deferred)=>call<"defer" | "requested" | null>('legacy_recovery',{receipt,deferred}),
    prepare: data=>call<string>('prepare',data),
    cancel: generation=>call<void>('cancel',{generation}),
    claim: id=>{receipt=id;return call<{generation:string;snapshot:Snapshot}|undefined>('claim',{receipt});},
    ack: (generation,session)=>call<void>('ack',{generation,session,receipt}),
  };
}
type Lease = {device: DeviceWorkspace; generation: string};
let prepared: Lease | undefined;
const claims = new WeakMap<Snapshot,Lease>();
let ownedLegacy = false;
let legacyRead: Promise<Snapshot | undefined> | undefined;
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

async function removeCheckpoint() {
  await storage("remove");
  window.localStorage.removeItem(marker);
  if (macWorkspace()) {
    window.localStorage.removeItem(migrationAttempt);
    window.localStorage.removeItem(legacyReceipt);
  }
  ownedLegacy = false;
  legacyRead = undefined;
}

export async function discardUpdateWorkspace() {
  // Cancellation is not an ACK for another process's pending restore.
  const lease = prepared;
  if (lease) {
    await lease.device.cancel(lease.generation);
    if (prepared === lease) prepared = undefined;
    return;
  }
  if (macWorkspace() && !ownedLegacy) return;
  await removeCheckpoint();
}

export async function saveUpdateWorkspace(version: string, build: string, device?: DeviceWorkspace) {
  if (!editor && !cached && !macWorkspace()) return;
  if (!macWorkspace()) device = undefined;
  else device ??= nativeWorkspace();
  if (!device && macWorkspace() && !ownedLegacy && window.localStorage.getItem(marker)) {
    throw new Error("pending workspace belongs to a previous install");
  }
  const { useChatStore } = await import("../stores/chat");
  const initial = useChatStore.getState();
  if (!editor && !cached && !initial.draftSession && !initial._draftMaterialization) return;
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
  if (macWorkspace()) {
    const payload: Snapshot = JSON.parse(plaintext);
    let generation: string;
    try {
      if (!device) throw new Error("native workspace unavailable");
      generation = await device.prepare(payload);
    } catch (error) {
      // Preserve navigation on supported devices. Never treat unsent work as empty.
      const {draft,input} = payload;
      if (draft?.text || draft?.firstMessageId || draft?.cwd ||
          (draft?.permissionMode && draft.permissionMode !== 'standard') ||
          input?.text || input?.attachments.length ||
          (!input && (!draft || editor || cached)) || snapshot() !== before) throw error;
      if (prepared) await discardUpdateWorkspace();
      if (snapshot() !== before) throw error;
      return;
    }
    if (!generation) throw new Error("missing workspace generation");
    try {
      if (snapshot() !== before) throw new Error("workspace changed before restart");
    } catch (error) {
      await device.cancel(generation);
      throw error;
    }
    prepared = {device,generation};
    return;
  }
  const key = await crypto.subtle.generateKey({name:"AES-GCM",length:256},false,["encrypt","decrypt"]);
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const ciphertext = await crypto.subtle.encrypt({name:"AES-GCM",iv},key,new TextEncoder().encode(plaintext));
  await storage("put",{key,iv,ciphertext});
  ownedLegacy = true;
  if (JSON.stringify(await decode()) !== plaintext || snapshot() !== before) {
    await discardUpdateWorkspace();
    throw new Error("workspace changed before restart");
  }
  window.localStorage.setItem(marker,"1");
}

export async function pendingWorkspace(device?: DeviceWorkspace) {
  if (macWorkspace()) {
    device ??= nativeWorkspace();
    if (!device) return;
  } else {
    device = undefined;
  }
  const legacy = window.localStorage?.getItem(marker);
  if (!legacy && !device) return;
  const {useUpdaterStore} = await import("../stores/updater");
  await useUpdaterStore.getState().initialize();
  const {lastInstall,currentVersion}=useUpdaterStore.getState();
  // Deserializing a legacy CryptoKey can itself require Keychain access.
  // Leave the checkpoint intact until an eligible receipt is available.
  if (lastInstall?.state !== "applied" || !currentVersion ||
      lastInstall.target_version !== currentVersion || !lastInstall.target_build?.trim()) return;
  const mac = macWorkspace();
  if (mac) {
    if (!lastInstall.id) return;
    if (device) {
      const claim = await device.claim(lastInstall.id);
      if (claim) {
        if (!claim.generation || !matchesReceipt(claim.snapshot,lastInstall)) return;
        claims.set(claim.snapshot,{device,generation:claim.generation});
        return claim.snapshot;
      }
    }
    if (!legacy || ownedLegacy || !device?.legacyRecovery || restored) return;
    const local = window.localStorage;
    // Old WebKit CryptoKeys can prompt merely by being deserialized. Normal
    // startup may bind the receipt, but only an explicit native launch can read.
    if (!legacyRead) {
      const prior = local.getItem(legacyReceipt) ?? local.getItem(migrationAttempt);
      if (prior && prior !== lastInstall.id) return;
      const decision = await device.legacyRecovery(lastInstall.id, prior === lastInstall.id);
      if (decision === "defer") {
        local.setItem(legacyReceipt, lastInstall.id);
        return;
      }
      if (decision !== "requested") return;
      local.setItem(migrationAttempt, lastInstall.id);
      if (local.getItem(migrationAttempt) !== lastInstall.id) return;
      legacyRead ??= decode();
    }
  }
  const checkpoint = await (mac ? legacyRead : decode());
  if (!checkpoint || checkpoint.version !== currentVersion || !matchesReceipt(checkpoint,lastInstall)) {
    if (!mac && (!checkpoint || Date.now()-checkpoint.saved>=86400000)) await discardUpdateWorkspace();
    return;
  }
  return checkpoint;
}

export function stageWorkspace(checkpoint: Snapshot) { restored=checkpoint; }
export function finishWorkspaceRestore(id: string) {
  if (!restored || id !== restored.id) return;
  const lease = claims.get(restored);
  const checkpoint = restored;
  const confirm = () => {
    if (restored !== checkpoint || editor?.id !== id) return;
    if (checkpoint.scrollTop != null) {
      const area=scrollArea();
      if (!area) return;
      area.scrollTop=checkpoint.scrollTop;
    }
    restored=undefined;
    window.dispatchEvent(new Event("beike:update-restored"));
    if (lease) void lease.device.ack(lease.generation,id).catch(()=>{});
    else void removeCheckpoint().catch(()=>{});
  };
  if (checkpoint.scrollTop != null) requestAnimationFrame(confirm);
  else confirm();
}
