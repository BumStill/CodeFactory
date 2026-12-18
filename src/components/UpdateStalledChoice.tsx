// SPDX-License-Identifier: Apache-2.0
import { invoke } from "../lib/tauri";
import { useUpdaterStore } from "../stores/updater";

const RELEASES_URL = "https://github.com/BumStill/CodeFactory/releases/tag";

async function openReleasePage(version: string) {
  const url = `${RELEASES_URL}/v${version}`;
  try {
    await invoke("plugin:shell|open", { path: url });
  } catch {
    window.open(url, "_blank");
  }
}

/** The way out when an update has nothing to wait for and still is not moving. */
export function UpdateStalledChoice({ version }: { version: string }) {
  const retryInstall = useUpdaterStore((s) => s.retryInstall);

  return (
    <>
      <p>更新暂时无法继续。可重试，或前往官方发布页下载对应版本。</p>
      <footer>
        <button type="button" onClick={() => void openReleasePage(version)}>手动下载</button>
        <button type="button" className="primary" onClick={() => void retryInstall()}>重试</button>
      </footer>
    </>
  );
}
