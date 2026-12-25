const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

const html = fs.readFileSync(".github/pages-redirect.html", "utf8");
const [, script] = html.match(/<script\b[^>]*>([\s\S]*?)<\/script\b[^>]*>/i);
const origin = "https://geiserx.github.io";

function destination(path) {
  const location = new URL(path, origin);
  let target;
  location.replace = href => { target = href; };
  vm.runInNewContext(script, { location, URL });
  return target;
}

for (const [from, to] of [
  ["/Telegram-Archive/", "/Archive-TG/"],
  ["/telegram-archive-mcp/", "/archive-tg-mcp/"],
]) {
  for (const suffix of ["", "guide/a%20page/?q=a%2Fb#part-2"]) {
    assert.equal(destination(from + suffix), origin + to + suffix);
  }
}
for (const path of ["/", "/Personal-Genome-Pipeline/docs/", "/Telegram-Archive-other/", "/missing"]) {
  assert.equal(destination(path), undefined);
}
