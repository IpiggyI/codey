import assert from "node:assert/strict";
import test from "node:test";

import { loadTypeScriptModule } from "./helpers/load-typescript-module.mjs";

test("codex launch proxy validator matches the launch-time constraints", async () => {
  const { validateCodexLaunchProxy } = await loadTypeScriptModule(
    new URL("../src/urlValidation.ts", import.meta.url),
  );

  for (const accepted of [
    "",
    "  ",
    "http://127.0.0.1:7890",
    "https://proxy.example.com:8443",
    "https://proxy.example.com",
    "socks5://127.0.0.1:1080",
    "socks5h://proxy.example.com:1080",
    "http://[::1]:7890",
    // 凭据交给本地认证中继，不交给 Chromium 命令行。
    "http://user:pass@proxy.example.com:8080",
    "socks5://user@127.0.0.1:1080",
    // 百分号解码按原始字节计数：86 个 %FF 是 86 字节，不要求是合法 UTF-8。
    `socks5://${"%FF".repeat(86)}@127.0.0.1:1080`,
    `socks5://${"%ff".repeat(255)}@127.0.0.1:1080`,
  ]) {
    assert.equal(validateCodexLaunchProxy(accepted), "", accepted);
  }

  for (const rejected of [
    // 只允许协议、地址、端口和认证信息。
    "http://127.0.0.1:7890/v1",
    "socks5://127.0.0.1:1080/v1",
    "http://127.0.0.1:7890?x=1",
    "http://127.0.0.1:7890#frag",
    // 空的 ? 或 # 也算存在查询或片段，后端同样拒绝。
    "http://proxy.example:7890?",
    "http://proxy.example:7890#",
    "socks5://127.0.0.1:1080?",
    "socks5://127.0.0.1:1080#",
    // SOCKS 必须显式端口。
    "socks5://127.0.0.1",
    "socks5h://proxy.example.com",
    "socks5://user:pass@proxy.example.com",
    // RFC 1929 的用户名和密码各限 255 字节。
    `socks5://${"u".repeat(256)}@127.0.0.1:1080`,
    `socks5h://user:${"p".repeat(256)}@127.0.0.1:1080`,
    `socks5://${"%FF".repeat(256)}@127.0.0.1:1080`,
    `socks5://user:${"%41".repeat(256)}@127.0.0.1:1080`,
    // 未指定地址与链路本地地址，后端同样拒绝。
    "http://0.0.0.0:7890",
    "socks5://0.0.0.0:1080",
    "http://169.254.1.1:7890",
    "http://[::]:7890",
    "http://[fe80::1]:7890",
    // 协议与格式。
    "ftp://proxy.example.com:21",
    "127.0.0.1:7890",
    "not a url",
  ]) {
    assert.notEqual(validateCodexLaunchProxy(rejected), "", rejected);
  }
});

test("socks launch proxy without a port reports the port error", async () => {
  const { validateCodexLaunchProxy } = await loadTypeScriptModule(
    new URL("../src/urlValidation.ts", import.meta.url),
  );

  for (const portless of ["socks5://127.0.0.1", "socks5h://proxy.example.com"]) {
    assert.equal(
      validateCodexLaunchProxy(portless),
      "Codex 启动代理的 SOCKS 地址必须带端口",
      portless,
    );
  }
  assert.equal(validateCodexLaunchProxy("socks5://127.0.0.1:1080"), "");
});

test("launch proxy credentials are detected only on valid addresses", async () => {
  const { codexLaunchProxyHasCredentials } = await loadTypeScriptModule(
    new URL("../src/urlValidation.ts", import.meta.url),
  );

  for (const credentialed of [
    "http://user:pass@proxy.example.com:8080",
    "socks5://user@127.0.0.1:1080",
  ]) {
    assert.equal(codexLaunchProxyHasCredentials(credentialed), true, credentialed);
  }
  for (const plain of ["", "http://127.0.0.1:7890", "socks5://127.0.0.1:1080", "socks5://u:p@host"]) {
    assert.equal(codexLaunchProxyHasCredentials(plain), false, plain);
  }
});
