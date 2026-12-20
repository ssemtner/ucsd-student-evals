/*
 * Logs into the UCSD SET site through SSO + Duo and hands out session cookies.
 *
 * The SET site is ASP.NET with session state, which serializes requests per
 * ASP.NET_SessionId: one session can only serve one request at a time. So
 * `POST /cookies?n=N` returns N independent sessions. Only the first needs a
 * Duo code; the rest are minted by dropping the evals site's cookies and
 * loading it again, which re-SSOs through the IdP session in about a second.
 */

import puppeteer from "puppeteer";
import { type Page } from "puppeteer";
import express from "express";
import dotenv from "dotenv";

dotenv.config();

for (const key of [
  "AUTHORIZATION",
  "CODE_URL",
  "CODE_AUTHORIZATION",
  "SSO_USERNAME",
  "SSO_PASSWORD",
]) {
  if (!process.env[key]) {
    throw new Error(`No ${key} environment variable set`);
  }
}

const SEARCH_URL =
  "https://academicaffairs.ucsd.edu/Modules/Evals/SET/Reports/Search.aspx";
const MAX_SESSIONS = 32;

function log(...args: unknown[]) {
  console.log(new Date().toISOString(), ...args);
}

async function toPasscodeForm(page: Page) {
  await page.goto(SEARCH_URL);

  await page.select("#authtype", "_eventId_authn/PasswordKrb");

  await page.waitForSelector("#ssousername");
  await page.type("#ssousername", process.env.SSO_USERNAME!);

  await page.waitForSelector("#ssopassword");
  await page.type("#ssopassword", process.env.SSO_PASSWORD!);

  await page.keyboard.press("Enter");

  // Duo prompt: "Other options", then the list of methods
  await page.waitForSelector(".button--link");
  await page.click(".button--link");
  await page.waitForSelector(".method-label");

  for (const label of await page.$$(".method-label")) {
    const text = await label.evaluate((node) => node.textContent?.trim());
    if (text === "Duo Mobile passcode") {
      await label.click();
      return;
    }
  }

  throw new Error("Could not find Duo Mobile passcode option");
}

async function getCode(): Promise<string> {
  log("requesting duo code");

  const result = await fetch(`${process.env.CODE_URL}/code`, {
    method: "POST",
    headers: {
      authorization: process.env.CODE_AUTHORIZATION!,
    },
    body: JSON.stringify({}),
  });

  if (!result.ok) {
    throw new Error(`Duo code service returned ${result.status}`);
  }

  const code = ((await result.json()) as { code: string }).code;
  log("got duo code");
  return code;
}

async function clickButtonByText(page: Page, prefix: string, timeout: number) {
  await page.waitForFunction(
    (p) =>
      [...document.querySelectorAll("button")].some((b) =>
        b.textContent?.trim().startsWith(p),
      ),
    { timeout },
    prefix,
  );
  await page.evaluate((p) => {
    [...document.querySelectorAll("button")]
      .find((b) => b.textContent?.trim().startsWith(p))!
      .click();
  }, prefix);
}

async function waitForEvalsSite(page: Page, timeout: number) {
  await page.waitForFunction(
    () =>
      location.host === "academicaffairs.ucsd.edu" &&
      document.readyState === "complete",
    { timeout },
  );
}

async function sessionCookies(page: Page) {
  const cookies = await page.cookies(SEARCH_URL);
  if (!cookies.some((c) => c.name === "ASP.NET_SessionId")) {
    throw new Error(`No ASP.NET_SessionId after login (at ${page.url()})`);
  }
  return cookies;
}

async function login(page: Page) {
  const [, code] = await Promise.all([toPasscodeForm(page), getCode()]);

  await page.waitForSelector("#passcode-input");
  await page.type("#passcode-input", code);

  await page.waitForSelector(".verify-button");
  await page.click(".verify-button");

  // "Is this your device?" (used to be #trust-browser-button)
  try {
    await clickButtonByText(page, "Yes, this is my device", 20000);
  } catch {
    log("no trust prompt");
  }

  await waitForEvalsSite(page, 30000);
  log("logged in");
}

async function mintSession(page: Page) {
  const current = await page.cookies(SEARCH_URL);
  await page.deleteCookie(
    ...current.map(({ name, domain, path }) => ({ name, domain, path })),
  );
  await page.goto(SEARCH_URL);
  await waitForEvalsSite(page, 20000);
  return sessionCookies(page);
}

async function getSessions(n: number) {
  const start = Date.now();
  const browser = await puppeteer.launch({
    executablePath: "/usr/bin/chromium",
    headless: true,
    defaultViewport: null,
    args: ["--no-sandbox", "--disable-gpu"],
  });

  try {
    const page = await browser.newPage();
    await page.setViewport({ width: 1080, height: 1024 });

    await login(page);

    const sessions = [await sessionCookies(page)];
    while (sessions.length < n) {
      sessions.push(await mintSession(page));
    }

    log(`${sessions.length} sessions in ${(Date.now() - start) / 1000}s`);
    return sessions;
  } finally {
    await browser.close();
  }
}

// One browser / Duo code at a time
let queue: Promise<unknown> = Promise.resolve();
function exclusive<T>(fn: () => Promise<T>): Promise<T> {
  const run = queue.then(fn, fn);
  queue = run.catch(() => {});
  return run;
}

const app = express();
const port = 3000;

// POST /cookies         -> one session: [cookie, ...]   (original format)
// POST /cookies?n=8     -> n sessions:  [[cookie, ...], ...]
app.post("/cookies", (req, res) => {
  if (req.headers.authorization !== process.env.AUTHORIZATION) {
    res.status(403).send("Forbidden");
    return;
  }

  const raw = req.query.n;
  const n =
    raw === undefined
      ? 1
      : Math.min(Math.max(Number.parseInt(String(raw), 10) || 1, 1), MAX_SESSIONS);

  exclusive(() => getSessions(n))
    .then((sessions) => res.send(raw === undefined ? sessions[0] : sessions))
    .catch((err) => {
      console.error(err);
      res.status(500).send({ error: String(err) });
    });
});

const server = app.listen(port, () => {
  log("Server running on port", port);
});

process.on("SIGTERM", () => {
  server.close(() => {
    log("Server closed");
    process.exit(0);
  });
});
