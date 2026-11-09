#!/usr/bin/env python3
"""Scrub scan: refuse site-specific words, addresses, keys and foreign commit identities before they reach the repository.

  scripts/scrub_scan.py                 scan every object reachable from HEAD
  scripts/scrub_scan.py --all           scan every object in the object store
  scripts/scrub_scan.py --range A..B    scan the objects that B adds over A (what a push sends)
  scripts/scrub_scan.py --hash WORD     print the hash line of WORD for scripts/scrub_terms.txt

What it checks, in blobs, tree entry names, commit and tag messages:
  - words whose salted hash is listed in scripts/scrub_terms.txt (host, site, user and place names of private setups; the
    list holds hashes only, so it does not publish the words it guards against)
  - IPv4 addresses outside 127/8, 0.0.0.0, the documentation ranges (192.0.2/24, 198.51.100/24, 203.0.113/24), the benchmark
    range 198.18/15, and 192.168/16 and 172.16/12 private use; every address in 10/8 is refused
  - e-mail addresses, absolute paths under the home directory root, SSH public keys, PEM private keys, WireGuard key lines,
    32-byte base64 keys
  - commits and tags: author, committer and tagger must be the identity in scripts/scrub_identity.txt; no AI co-author or
    generated-by trailer in a message
Hits listed in scripts/scrub_accepted.txt (check name, object type, full object hash) are printed as ACCEPTED and do not
count. Prints the check name, the object and a count, never the matched text. Exit status 1 on any other hit."""
import hashlib, os, re, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
SALT = "udp2nlane-scrub:"


def h(word):
    return hashlib.sha256((SALT + word.lower()).encode()).hexdigest()[:20]


def load(name):
    p = os.path.join(HERE, name)
    if not os.path.exists(p):
        return []
    return [l.split("#")[0].strip() for l in open(p) if l.split("#")[0].strip()]


TERMS = set(load("scrub_terms.txt"))
ACCEPTED = {tuple(f.strip() for f in l.split("|")) for l in load("scrub_accepted.txt") if l.count("|") == 2}
IDENTITY = (load("scrub_identity.txt") or [""])[0]
ALLOWED_EMAILS = {IDENTITY[IDENTITY.find("<") + 1:IDENTITY.find(">")]} if "<" in IDENTITY else set()
TOKEN = re.compile(r"[A-Za-z0-9]+")
# patterns are built from pieces so that this file does not match itself
PATTERNS = {
    "IPv4 in 10/8": re.compile(r"(?<![\d.])10\.\d{1,3}\.\d{1,3}\.\d{1,3}(?![\d])|(?<![\d.])10\.\d{1,3}\.\$"),
    "public IPv4": re.compile(r"(?<![\d.])(?!10\.|127\.|0\.0\.0\.0|192\.0\.2\.|198\.51\.100\.|203\.0\.113\.|198\.1[89]\.|192\.168\.|"
                              r"172\.(1[6-9]|2\d|3[01])\.|255\.|224\.|169\.254\.)(25[0-5]|2[0-4]\d|1?\d?\d)(\.(25[0-5]|2[0-4]\d|1?\d?\d)){3}(?![\d.])"),
    "e-mail": re.compile(r"[A-Za-z0-9._%+-]+" + "@" + r"[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}"),
    "home path": re.compile("/" + "home" + "/[a-z_][a-z0-9_-]*"),
    "SSH key": re.compile("ssh-" + "(ed25519|rsa) AAAA"),
    "PEM private key": re.compile("BEGIN [A-Z ]*" + "PRIVATE" + " KEY"),
    "WireGuard key line": re.compile(r"(?i)(Private" + r"Key|Preshared" + r"Key)\s*=\s*[A-Za-z0-9+/]{20,}"),
    "base64 key": re.compile(r"(?<![A-Za-z0-9+/])[A-Za-z0-9+/]{43}=(?![A-Za-z0-9+/=])"),
}
MSG_PATTERNS = {
    "AI trailer": re.compile(r"(?im)^(co-" + "authored-by|gene" + r"rated with)\b.*(cl" + "aude|anth" + "ropic|ai|gpt|copilot)"),
}


def scan_text(text, where, hits):
    for tok in TOKEN.findall(text):
        # mixed-case tokens such as test interface names (wgB1) are not words of a text
        if len(tok) >= 3 and (tok.islower() or tok.isupper() or tok.istitle() or tok.isdigit()) and h(tok) in TERMS:
            hits.setdefault(("listed word", where), 0)
            hits[("listed word", where)] += 1
    for name, r in PATTERNS.items():
        ms = [m.group(0) for m in r.finditer(text)]
        if name == "e-mail":
            ms = [m for m in ms if m not in ALLOWED_EMAILS]
        if ms:
            hits[(name, where)] = hits.get((name, where), 0) + len(ms)


def objects(args):
    git = ["git"]
    if args and args[0] == "--all":
        out = subprocess.run(git + ["cat-file", "--batch-all-objects", "--batch-check=%(objectname)"], capture_output=True, text=True, check=True).stdout
        return out.split()
    if args and args[0] == "--range":
        a, b = args[1].split("..")
        spec = [b] + (["--not", a] if a and set(a) != {"0"} else ["--not", "--remotes"])
    else:
        spec = ["HEAD"]
    out = subprocess.run(git + ["rev-list", "--objects"] + spec, capture_output=True, text=True, check=True).stdout
    return [l.split()[0] for l in out.splitlines() if l]


def main(args):
    if args[:1] == ["--hash"]:
        for w in args[1:]:
            print(h(w))
        return 0
    if args[:1] in (["-h"], ["--help"]):
        print(__doc__)
        return 0
    shas = objects(args)
    hits, full = {}, {}
    p = subprocess.Popen(["git", "cat-file", "--batch"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    for sha in shas:
        p.stdin.write((sha + "\n").encode()); p.stdin.flush()
        hdr = p.stdout.readline().split()
        if len(hdr) < 3:
            continue
        typ, size = hdr[1].decode(), int(hdr[2])
        data = p.stdout.read(size); p.stdout.read(1)
        where = "%s %s" % (typ, sha[:10])
        full[where] = (typ, sha)
        if typ == "tree":
            names, i = [], 0
            while i < len(data):
                sp = data.index(b" ", i); nul = data.index(b"\0", sp)
                names.append(data[sp + 1:nul].decode(errors="replace")); i = nul + 21
            scan_text("\n".join(names), where, hits)
            continue
        text = data.decode(errors="replace")
        if typ in ("commit", "tag"):
            head, _, body = text.partition("\n\n")
            for l in head.split("\n"):
                if l.startswith(("author ", "committer ", "tagger ")) and IDENTITY and IDENTITY not in l:
                    hits[("foreign identity", where)] = hits.get(("foreign identity", where), 0) + 1
            for name, r in MSG_PATTERNS.items():
                if r.search(body):
                    hits[(name, where)] = hits.get((name, where), 0) + 1
            text = body
        scan_text(text, where, hits)
    p.stdin.close()
    accepted = {k: n for k, n in hits.items() if (k[0],) + full.get(k[1], ("", "")) in ACCEPTED}
    for (name, where), n in sorted(hits.items()):
        print("%s %-20s %-20s x%d" % ("ACCEPTED" if (name, where) in accepted else "HIT", name, where, n))
    bad = sum(hits.values()) - sum(accepted.values())
    print("scrub scan: %d objects, %d hits" % (len(shas), bad) + (", %d accepted" % sum(accepted.values()) if accepted else ""))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
