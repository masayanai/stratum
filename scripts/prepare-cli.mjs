import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

// Tauri runs beforeBuildCommand in ui/. CI runs this from the workspace root.
const root = fileURLToPath(new URL("../", import.meta.url));
const target = process.env.TAURI_ENV_TARGET_TRIPLE?.trim() ||
  execFileSync("rustc", ["--print", "host-tuple"], { encoding: "utf8" }).trim();

execFileSync("cargo", [
  "build", "--locked", "--release", "-p", "stratum-cli",
  "--target", target, "--target-dir", "target",
], { cwd: root, stdio: "inherit" });

// Tauri strips the target suffix when it copies the CLI next to the desktop.
const ext = target.includes("-windows-") ? ".exe" : "";
const sidecars = join(root, "target", "sidecars");
mkdirSync(sidecars, { recursive: true });
copyFileSync(
  join(root, "target", target, "release", `stratum-cli${ext}`),
  join(sidecars, `stratum-cli-${target}${ext}`),
);
