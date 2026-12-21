import { chmodSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { isIP } from "node:net";
import { join } from "node:path";
import guestFile from "../dist/guest.bin" with { type: "file" };
import type { Box } from "./boxes";
import { type Config, docker, DockerError, fail, randomID } from "./common";
import { mountFieldSafe } from "./volumes";

export function installGuest(config: Config) {
  const helper = join(config.dir, "guest");
  if (!mountFieldSafe(helper)) throw Error("Invalid data path for mounts");
  const temp = helper + "." + randomID();
  writeFileSync(temp, readFileSync(guestFile), { flag: "wx", mode: 0o700 });
  chmodSync(temp, 0o755);
  renameSync(temp, helper);
}

export const container = (box: Box) => "sandport-" + box.id;

export function local(config: Config, box: Box, probe: boolean) {
  return {
    cmd: [join(config.dir, "guest"), probe ? "--probe" : "--local"],
    cwd: join(config.dir, "boxes", box.id, "workspace"),
    env: { SANDPORT_ENV: JSON.stringify(box.env) },
  };
}

export async function inspect(box: Box) {
  const format = '{{index .Config.Labels "sandport.id"}} {{.State.Status}} {{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}';
  let out: string;
  try {
    out = await docker(["inspect", "--type", "container", "--format", format, container(box)]);
  } catch (error) {
    if (!(error instanceof DockerError && error.detail.includes("No such"))) throw error;
    box.ip = "";
    box.state = "lost";
    box.paused = false;
    return;
  }
  const [id, status, ip] = out.split(/\s+/);
  if (id !== box.id || !status) throw Error("Unexpected container identity");
  box.paused = status === "paused";
  if (status !== "running") {
    box.ip = "";
    if (box.state !== "archived") box.state = "stopped";
    return;
  }
  if (!isIP(ip)) throw Error("Missing bridge address");
  box.state = "running";
  box.ip = ip;
}

export async function startContainer(box: Box) {
  await docker([box.paused ? "unpause" : "start", container(box)]);
  await inspect(box);
  if (box.state !== "running") fail(503, "unavailable", "Container did not stay running");
}

export async function boot(config: Config, box: Box, image: string, entry: string,
  env: Record<string, string>, mounts: string[], internet: boolean) {
  if (config.backend === "local") {
    const probe = Bun.spawn({ ...local(config, box, true), timeout: 5000, killSignal: "SIGKILL",
      stdin: "ignore", stdout: "ignore", stderr: "ignore" });
    if (await probe.exited !== 0) throw Error("Namespace probe failed");
    return;
  }
  const name = container(box);
  const label = "sandport.id=" + box.id;
  await docker(["network", "create", "--label", label, ...(internet ? [] : ["--internal"]), name]);
  const args = ["create", "--name", name, "--label", label, "--network", name,
    "--pull=never", "--init", "--cap-drop=MKNOD", "--cpus", String(box.cpu),
    "--memory", box.ram + "m", "--pids-limit", "512", "--log-opt", "max-size=10m",
    "--log-opt", "max-file=2", "--env-file", "/dev/stdin",
    "--mount", "type=bind,source=" + join(config.dir, "guest") + ",target=/.sandport,readonly", ...mounts];
  if (entry) {
    const [executable, ...rest] = entry.trim().split(/\s+/);
    if (!executable) throw Error("Invalid entrypoint");
    args.push("--entrypoint", executable, image, ...rest);
  } else if (box.template === "default" && config.template === "default") {
    args.push("--security-opt=no-new-privileges", "--cap-drop=ALL", "--workdir=/workspace",
      "--entrypoint", "/.sandport", image, "--idle");
  } else {
    args.push(image);
  }
  const vars = Object.entries(env).map(([k, v]) => k + "=" + v + "\n").join("");
  await docker(args, vars);
  await startContainer(box);
}

export async function cleanup(box: Box) {
  const name = container(box);
  try {
    await docker(["rm", "-fv", name]);
  } catch (error) {
    if (!(error instanceof DockerError && error.detail.includes("No such container"))) throw error;
  }
  try {
    await docker(["network", "rm", name]);
  } catch (error) {
    if (!(error instanceof DockerError && error.detail.includes("not found"))) throw error;
  }
}
