#!/usr/bin/env bun
/**
 * `bun run secrets:scan [--base <ref>]`: fails on a credential in any commit in
 * base..HEAD. Every commit, not the net diff: a key added and later removed
 * still lands in history, and so do commit messages. Uses only the
 * fixed-format rules; the index's keyword and entropy rules are too loose for
 * a gate that review already backs up.
 *
 * Exit codes: 0 clean, 1 findings, 2 could not scan.
 */
import path from "path";
import { parseArgs } from "util";
import { findFormatSecrets } from "../src/index/secrets";

interface Finding {
  commit: string;
  where: string;
  line: number;
  rule: string;
  masked: string;
}

const COMMIT_MESSAGE = "(commit message)";
const CREDENTIAL_FILE = "credential-file";
const SHOWN_PREFIX = 4;

function mask(secret: string): string {
  return `${secret.slice(0, SHOWN_PREFIX)}… (${secret.length} chars)`;
}

export function isCredentialFile(file: string): boolean {
  const name = path.posix.basename(file);
  if (name === ".env" || name.startsWith(".env.")) return name !== ".env.example";
  return (
    /\.(?:pem|key|p12|pfx|jks|keystore)$/i.test(name) ||
    /^id_(?:rsa|dsa|ecdsa|ed25519)(?:_sk)?$/.test(name)
  );
}

function git(args: string[]): string {
  const proc = Bun.spawnSync(["git", ...args], { stdout: "pipe", stderr: "pipe" });
  if (proc.exitCode !== 0) {
    throw new Error(`git ${args.join(" ")}: ${proc.stderr.toString().trim()}`);
  }
  return proc.stdout.toString();
}

function scanLine(text: string, commit: string, where: string, line: number): Finding[] {
  return findFormatSecrets(text).map((hit) => ({
    commit,
    where,
    line,
    rule: hit.rule,
    masked: mask(text.slice(hit.start, hit.end)),
  }));
}

const COMMIT_SEPARATOR = "\u0000commit ";

/** Lines each commit adds, parsed from a zero-context patch log. */
export function scanPatchLog(log: string): Finding[] {
  const findings: Finding[] = [];
  let commit = "";
  let file = "";
  let lineNumber: number | undefined;
  for (const line of log.split("\n")) {
    if (line.startsWith(COMMIT_SEPARATOR)) {
      commit = line.slice(COMMIT_SEPARATOR.length);
      file = "";
      lineNumber = undefined;
    } else if (line.startsWith("diff --git ")) {
      file = "";
      lineNumber = undefined;
    } else if (line.startsWith("@@ ")) {
      lineNumber = Number(/\+(\d+)/.exec(line)?.[1] ?? 0);
    } else if (lineNumber !== undefined) {
      if (line.startsWith("+") && file !== "") {
        findings.push(...scanLine(line.slice(1), commit, file, lineNumber));
      }
      if (line.startsWith("+") || line.startsWith(" ")) lineNumber++;
    } else if (line.startsWith("+++ ")) {
      file = line === "+++ /dev/null" ? "" : line.replace(/^\+\+\+ b\//, "");
    }
  }
  return findings;
}

/** Each commit's full message, scanned line by line. */
export function scanMessageLog(log: string): Finding[] {
  const findings: Finding[] = [];
  for (const record of log.split("\u0000")) {
    const [commit = "", ...message] = record.replace(/^\n/, "").split("\n");
    message.forEach((text, index) => {
      findings.push(...scanLine(text, commit, COMMIT_MESSAGE, index + 1));
    });
  }
  return findings;
}

function scanAddedFiles(range: string): Finding[] {
  const commits = git(["rev-list", "--parents", range]).trim().split("\n").filter(Boolean);
  const findings: Finding[] = [];
  for (const record of commits) {
    const [commit, parent] = record.split(" ");
    const files = git([
      "diff-tree",
      "--root",
      "--no-commit-id",
      "--no-renames",
      "--diff-filter=A",
      "--name-only",
      "-r",
      "-z",
      ...(parent ? [parent, commit] : [commit]),
    ]);
    for (const file of files.split("\u0000").filter(isCredentialFile)) {
      findings.push({ commit, where: file, line: 0, rule: CREDENTIAL_FILE, masked: "" });
    }
  }
  return findings;
}

function main(): number {
  const { values } = parseArgs({ options: { base: { type: "string", default: "origin/main" } } });
  const base = git(["rev-parse", "--verify", "--end-of-options", `${values.base}^{commit}`]).trim();
  const range = `${base}..HEAD`;
  const patches = git([
    "log",
    "-p",
    "--diff-merges=first-parent",
    "--no-renames",
    "--no-textconv",
    "--text",
    "--no-color",
    "--no-ext-diff",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--unified=0",
    "--inter-hunk-context=0",
    "--format=%x00commit %H",
    range,
  ]);
  const messages = git(["log", "-z", "--format=%H%n%B", range]);
  const findings = [
    ...scanPatchLog(patches),
    ...scanMessageLog(messages),
    ...scanAddedFiles(range),
  ];
  const commits = git(["rev-list", "--count", range]).trim();

  if (findings.length === 0) {
    console.log(`secrets:scan: ${commits} commit(s) in ${values.base}..HEAD, no credentials found`);
    return 0;
  }
  for (const f of findings) {
    const where = f.where.replace(
      /[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]/gu,
      (character) => `\\u{${Number(character.codePointAt(0)).toString(16)}}`,
    );
    const at = f.line > 0 ? `${where}:${f.line}` : where;
    console.error(`${f.commit.slice(0, 10)} ${at} [${f.rule}] ${f.masked}`);
  }
  console.error(`secrets:scan: ${findings.length} finding(s). Rotate any real credential.`);
  if (
    findings.some((finding) => finding.rule !== CREDENTIAL_FILE && finding.rule !== "private-key")
  ) {
    console.error('For a line-based false positive, add "allow-secret <rule>" on that line.');
  }
  return 1;
}

if (import.meta.main) {
  try {
    process.exit(main());
  } catch (error) {
    console.error(`secrets:scan: ${error instanceof Error ? error.message : String(error)}`);
    process.exit(2);
  }
}
