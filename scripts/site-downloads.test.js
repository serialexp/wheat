import { expect, test } from "bun:test";

const html = await Bun.file(new URL("../site/index.html", import.meta.url)).text();

test("the install section links all release archives and the release checksums", () => {
  const install = html.split('<section id="install"')[1].split("<footer")[0];
  const downloads = install.split('<section class="downloads"')[1].split("</section>")[0];
  const asset = /https:\/\/gothab\.io\/api\/v1\/repos\/serialexp\/wheat\/releases\/([\da-f-]+)\/assets\/([\da-f-]+)/gu;
  const links = Array.from(downloads.matchAll(asset));
  expect(links).toHaveLength(7);
  expect(new Set(links.map((link) => link[1])).size).toBe(1);
  expect(new Set(links.map((link) => link[2])).size).toBe(7);
  expect(downloads).toMatch(/\/assets\/[\da-f-]+">SHA256SUMS<\/a>/u);
});

test("the published v0.3.16 macOS archives are labeled server only", () => {
  const downloads = html.split('<section class="downloads"')[1].split("</section>")[0];
  expect(downloads).toContain("Wheat v0.3.16");
  const rows = Array.from(downloads.matchAll(/<li>(.*?)<\/li>/gu), (match) => match[1]);
  expect(rows).toHaveLength(6);
  for (const row of rows) {
    const linux = row.includes(">Linux");
    if (!linux) expect(row).toMatch(/>macOS · /u);
    expect(row).toContain(linux ? ">CLI + server<" : ">Server only<");
  }
  expect(rows.filter((row) => row.includes(">Linux"))).toHaveLength(4);
  expect(rows.filter((row) => row.includes(">macOS"))).toHaveLength(2);
});

test("the withdrawn Windows archive is not offered", () => {
  const downloads = html.split('<section class="downloads"')[1].split("</section>")[0];
  expect(downloads).not.toMatch(/windows/iu);
});

test("the v0.3.16 downloads say that the macOS server can't create repositories", () => {
  const downloads = html.split('<section class="downloads"')[1].split("</section>")[0];
  expect(downloads).toMatch(/On macOS, the v0\.3\.16 server can't create repositories/u);
  expect(downloads).toContain("<code>storage/</code> and <code>repository.head</code>");
  expect(downloads).toContain("--data-dir");
});
