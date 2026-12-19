// Rust 从安装包传入候选资源。只编译改写后的脚本，不执行 Codex 代码。
import { createInterface } from "node:readline";
import { runInNewContext, SourceTextModule } from "node:vm";
import { loadStartupPatchTemplate } from "./startup-patch.mjs";

const failures = [];
let asset;
const modes = [];
for (const disablePet of [false, true]) {
  const script = await loadStartupPatchTemplate({ disablePet });
  const patch = runInNewContext(`${script};__codeyRendererPatchEntry`, {
    URL,
    __codeyPatchLog(record) {
      failures.push(`${asset}  disablePet=${disablePet}  ${JSON.parse(record).message}`);
    },
  });
  const items = JSON.parse(script.split("/*codey-renderer-patch-items*/")[1].split("/*end-codey-renderer-patch-items*/")[0]);
  const missing = new Set(items.filter(item => !item.legacy && (!item.disablePet || disablePet)));
  modes.push({ disablePet, patch, missing, js: 0, css: 0 });
}
for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
  const [name, source] = JSON.parse(line);
  asset = name;
  const url = `app://-/assets/${name}`;
  for (const mode of modes) {
    const result = mode.patch(url, source);
    if (result === null) continue;
    for (const item of mode.missing) {
      if (item.alternatives.some(group => group.every(literal => source.includes(literal)))) {
        mode.missing.delete(item);
      }
    }
    if (name.endsWith(".css")) {
      mode.css++;
    } else {
      mode.js++;
      try {
        new SourceTextModule(result, { identifier: name });
      } catch (error) {
        failures.push(`${name}  改写后语法错误  ${error.message}`);
      }
    }
    if (mode.patch(url, result) !== null) failures.push(`${name}  重复执行时再次改写`);
  }
}
for (const { disablePet, missing, js, css } of modes) {
  for (const item of missing) failures.push(`disablePet=${disablePet} 找不到改写目标 ${item.label}`);
  console.log(`disablePet=${disablePet}，改写 ${js} 个脚本和 ${css} 份样式`);
  if (!js || !css) failures.push(`disablePet=${disablePet} 缺少脚本或样式改写`);
}
if (failures.length) {
  console.error(failures.join("\n"));
  process.exitCode = 1;
}
