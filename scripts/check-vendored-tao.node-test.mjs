import assert from "node:assert/strict";
import test from "node:test";
import {
  assertVendoredTaoResolution,
  checkVendoredTao,
} from "./check-vendored-tao.mjs";

const fixture = {
  manifest: '[patch.crates-io]\ntao = { path = "vendor/tao" }',
  vendoredManifest: '[package]\nname = "tao"\nversion = "0.34.6"',
  lock: `
version = 4

[[package]]
name = "cc-switch"
version = "3.20.4-3"
dependencies = ["tauri"]

[[package]]
name = "tauri"
version = "2.10.3"
dependencies = ["tauri-runtime-wry"]

[[package]]
name = "tauri-runtime-wry"
version = "2.10.1"
dependencies = ["tao"]

[[package]]
name = "tao"
version = "0.34.6"
`,
};

test("the repository lock resolves Tauri to the vendored tao", () => {
  checkVendoredTao();
});

test("rejects the Dependabot resolution with registry tao and an unused patch", () => {
  const lock = fixture.lock.replace(
    'name = "tao"\nversion = "0.34.6"',
    `name = "tao"
version = "0.37.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[patch.unused]]
name = "tao"
version = "0.34.6"`,
  );
  assert.throws(
    () => assertVendoredTaoResolution({ ...fixture, lock }),
    /Cargo.lock must resolve only the vendored tao 0\.34\.6/,
  );
});

test("rejects an additional registry tao even when the vendored entry remains", () => {
  const lock = `${fixture.lock}
[[package]]
name = "tao"
version = "0.37.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
`;
  assert.throws(
    () => assertVendoredTaoResolution({ ...fixture, lock }),
    /Cargo.lock must resolve only the vendored tao/,
  );
});

test("rejects a vendored tao entry no longer used by Tauri", () => {
  const lock = fixture.lock.replace(
    'dependencies = ["tao"]',
    "dependencies = []",
  );
  assert.throws(
    () => assertVendoredTaoResolution({ ...fixture, lock }),
    /Cargo.lock must resolve tauri-runtime-wry to a single tao dependency/,
  );
});

test("rejects a manifest that changes the patch location", () => {
  assert.throws(
    () =>
      assertVendoredTaoResolution({
        ...fixture,
        manifest: fixture.manifest.replace("vendor/tao", "../tao"),
      }),
    /Cargo.toml must patch crates.io tao with vendor\/tao/,
  );
});
