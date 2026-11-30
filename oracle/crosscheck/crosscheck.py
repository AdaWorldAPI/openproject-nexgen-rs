#!/usr/bin/env python3
"""Three-witness cross-check of the WorkPackage create-admission claims.

    python3 -I crosscheck.py --root <nexgen tree> --store <charon store dir> \
        --ra <sag-ra-probe GRAPH=1 XREFS=1 output> --claims claims.tsv \
        [--charon-kythe op_contracts.kythe.json ...] --out <dir>

Witnesses, per claim line of claims.tsv (caller, callee, kind):

  Rails     the ledger verdict in oracle/charon/reconcile-create-admission.md
            (produced by tests/reconcile_create_admission.rs from the ruff harvest)
  Charon    the store rows (CALLS_RESOLVED / MAY_DISPATCH / REFERENCES) and residuals
  RA        rust-analyzer call rows and occurrences (lance-graph sag-ra-probe)
  Kythe     both Rust witnesses converted to Kythe entries in one graph
            (Charon: `ruff_charon kythe`; RA: this script), asked again through the
            graph's edges, so a lossy conversion shows up as a disagreement

Rust symbols are joined by source position, not by spelling: a Charon DEFINES span
holds the rust-analyzer node whose name sits inside it (innermost wins, last path
segment must agree). Items Charon does not define (trait declarations, dependencies)
are joined by spelling after dropping rust-analyzer's kind suffixes.

The rule: rust-analyzer can only downgrade. A line Charon witnesses and rust-analyzer
definitively lacks is DISPUTED; a line only rust-analyzer witnesses is EVIDENCED-by-RA,
which changes no verdict and no lifecycle status.

Outputs in --out: lines.tsv (one row per claim line), claims.tsv (one per claim),
kythe.json (the merged Kythe entries), kythe_call_pins.tsv (pins in the shape
lance-graph's kythe_calls_check.py reads, for a run where Kythe's tools exist).
"""
import argparse
import base64
import json
import os
import re
import sys
from collections import defaultdict

CORPUS = "nexgen"
FN_KINDS = {"Function", "Method", "StaticMethod", "TraitMethod"}
KYTHE_KIND = {
    "Function": "function", "Method": "function", "TraitMethod": "function",
    "StaticMethod": "function", "Struct": "record", "Enum": "record", "Union": "record",
    "Trait": "interface", "Module": "package", "Constant": "variable",
    "StaticVariable": "variable", "Field": "variable", "Variable": "variable",
    "Macro": "macro", "TypeAlias": "talias",
}


# ---------- inputs ----------

def read_tsv(path):
    with open(path) as fh:
        for line in fh:
            if line.startswith("#") or not line.strip():
                continue
            yield line.rstrip("\n").split("\t")


def load_store(d):
    rows, residual = [], {}
    for f in sorted(os.listdir(d)):
        if f.endswith(".rows.tsv"):
            for c in read_tsv(os.path.join(d, f)):
                rows.append(c)
        elif f.endswith(".residuals.tsv"):
            for c in read_tsv(os.path.join(d, f)):
                residual[c[1]] = c[0]
    defines = {}
    for c in rows:
        if c[0] == "DEFINES" and len(c) >= 7 and c[5]:
            defines[c[1]] = (c[4], int(c[5]), int(c[6]))
    return rows, residual, defines


def load_ra(path):
    nodes, calls, occ, macros, files = [], [], [], defaultdict(list), set()
    with open(path) as fh:
        for line in fh:
            c = line.rstrip("\n").split("\t")
            t = c[0]
            if t == "node" and len(c) == 9:
                nodes.append({"id": c[1], "kind": c[2], "file": c[3], "ns": int(c[4]),
                              "ne": int(c[5]), "bs": int(c[6]), "be": int(c[7])})
            elif t == "call" and len(c) == 7:
                calls.append({"caller": c[1], "callee": c[2], "ckind": c[3], "file": c[4],
                              "s": int(c[5]), "e": int(c[6])})
            elif t == "occ" and len(c) == 7:  # XREFS form: occ moniker kind file s e role
                occ.append({"id": c[1], "kind": c[2], "file": c[3], "s": int(c[4]),
                            "e": int(c[5]), "role": c[6]})
            elif t == "macro" and len(c) == 4:
                macros[c[1]].append((int(c[2]), int(c[3])))
            elif t == "file" and len(c) == 3:
                files.add(c[1])
    return nodes, calls, occ, macros, files


def load_ledger(root):
    """row number -> (join key, verdict) from the generated reconciliation report."""
    out = {}
    p = os.path.join(root, "oracle/charon/reconcile-create-admission.md")
    for line in open(p):
        m = re.match(r"\| (\d+) \| `([^`]*)` \| [^|]* \| ([^|]*) \|", line)
        if m:
            out[m.group(1)] = (m.group(2), m.group(3).strip())
    return out


# ---------- joins ----------

def norm_ra(ident):
    """`op_services::work_packages/::mutation/::CreationStore#::insert_wp().` ->
    `op_services::work_packages::mutation::CreationStore::insert_wp`."""
    parts = ident.split("::")
    return "::".join(re.sub(r"(\(\)\.|\(\)|\[\]|[/#.!:])$", "", p) for p in parts)


def last_seg(charon_name):
    return charon_name.split("::")[-1]


def ra_last(ident):
    return norm_ra(ident).split("::")[-1]


class Join:
    def __init__(self, defines, nodes):
        self.defines = defines
        self.by_file = defaultdict(list)
        for n in nodes:
            self.by_file[n["file"]].append(n)
        self.by_norm = defaultdict(list)
        for n in nodes:
            self.by_norm[norm_ra(n["id"])].append(n)
        self.memo = {}

    def __call__(self, name):
        if name in self.memo:
            return self.memo[name]
        hit, how = None, "UNJOINED"
        if name in self.defines:
            f, s, e = self.defines[name]
            cands = [n for n in self.by_file.get(f, [])
                     if s <= n["ns"] and n["ne"] <= e and ra_last(n["id"]) == last_seg(name)]
            if len(cands) == 1 or (cands and len({c["id"] for c in cands}) == 1):
                hit, how = cands[0], "SPAN"
            elif cands:
                cands.sort(key=lambda n: n["be"] - n["bs"])
                hit, how = cands[0], "SPAN-innermost"
        if hit is None:
            c = self.by_norm.get(name, [])
            if len({n["id"] for n in c}) == 1:
                hit, how = c[0], "SPELLING"
        self.memo[name] = (hit, how)
        return hit, how


# ---------- witnesses ----------

def charon_line(rows_by_subject, residual, defines, caller, callee, kind):
    if caller not in defines:
        return "NOT_EXTRACTED", ""
    hits = []
    for c in rows_by_subject.get(caller, []):
        obj = c[2].split(" via ")[0]
        if obj != callee:
            continue
        if kind in ("call", "dispatch") and c[0] in ("CALLS_RESOLVED", "MAY_DISPATCH", "UNRESOLVED_CALL"):
            hits.append(f"{c[0]} {c[4]}@{c[5]}..{c[6]}")
        elif kind == "ref" and c[0] == "REFERENCES":
            hits.append(f"{c[0]} {c[4]}@{c[5]}..{c[6]}")
    if hits:
        return "PRESENT", "; ".join(hits)
    if residual.get(caller) == "BODY_NOT_STRUCTURED":
        return "NOT_STRUCTURED", "residual BODY_NOT_STRUCTURED"
    return "ABSENT", ""


def ra_line(join, calls_by_caller, occ_by_id, macros, caller, callee, kind, observed):
    rc, how_c = join(caller)
    if rc is None:
        return "UNJOINED", f"caller {how_c}", None
    re_, how_e = join(callee)
    hits = []
    if kind in ("call", "dispatch"):
        for c in calls_by_caller.get(rc["id"], []):
            if (re_ is not None and c["callee"] == re_["id"]) or norm_ra(c["callee"]) == callee:
                hits.append(c)
        if hits:
            return "PRESENT", "; ".join(f"call {c['ckind']} {c['file']}@{c['s']}..{c['e']}" for c in hits), hits
    else:
        if re_ is not None:
            for o in occ_by_id.get(re_["id"], []):
                if o["role"] == "ref" and o["file"] == rc["file"] and rc["bs"] <= o["s"] and o["e"] <= rc["be"]:
                    hits.append(o)
        if hits:
            return "PRESENT", "; ".join(f"ref {o['file']}@{o['s']}..{o['e']}" for o in hits), hits
    if re_ is None and kind == "ref":
        return "UNJOINED", f"callee {how_e}", None
    # A missing artifact is not an empty one: absence counts only where the RA run
    # produced call rows at all and indexed the caller's file.
    if not observed(rc["file"]):
        return "UNOBSERVED", "RA artifact has no call rows or did not index the caller's file", None
    if any(s < rc["be"] and rc["bs"] < e for s, e in macros.get(rc["file"], [])):
        return "UNKNOWN", "caller body contains a macro call with arguments (RA misses calls inside them)", None
    return "ABSENT", f"caller joined by {how_c}", None


# ---------- Kythe ----------

def b64(b):
    return base64.b64encode(b).decode("ascii")


def vname(sig="", path="", lang=""):
    return {"signature": sig, "corpus": CORPUS, "root": "", "path": path, "language": lang}


def ra_kythe(root, nodes, calls, occ, join_names, crates):
    """RA facts as Kythe entries. Claim symbols take the Charon spelling (via the join)
    so both witnesses land on one node; anchors are `@ra:s:e`, so a reference keeps
    the witness that produced it."""
    sig_of = {}
    for name, (n, _) in join_names.items():
        if n is not None:
            sig_of[n["id"]] = name
    # Items outside the workspace (no RA node) join by spelling, as ra_line does.
    wanted = set(join_names)
    sig = lambda ident: sig_of.get(ident) or (norm_ra(ident) if norm_ra(ident) in wanted else ident)
    keep = lambda f: any(f.startswith(c) for c in crates)
    out, seen, texts = [], set(), {}

    def emit(e):
        k = json.dumps(e, sort_keys=True)
        if k not in seen:
            seen.add(k)
            out.append(e)

    def fact(src, name, val):
        emit({"source": src, "fact_name": name, "fact_value": b64(val)})

    def file_node(path):
        if path not in texts:
            texts[path] = open(os.path.join(root, path), "rb").read()
            fn = vname(path=path)
            fact(fn, "/kythe/node/kind", b"file")
            fact(fn, "/kythe/text", texts[path])

    def anchor(path, s, e):
        file_node(path)
        a = vname(f"@ra:{s}:{e}", path, "rust")
        fact(a, "/kythe/node/kind", b"anchor")
        fact(a, "/kythe/loc/start", str(s).encode())
        fact(a, "/kythe/loc/end", str(e).encode())
        return a

    for n in nodes:
        if not keep(n["file"]) or n["kind"] not in KYTHE_KIND:
            continue
        sym = vname(sig(n["id"]), "", "rust")
        fact(sym, "/kythe/node/kind", KYTHE_KIND[n["kind"]].encode())
        if n["kind"] in FN_KINDS and n["be"] > n["bs"]:
            a = anchor(n["file"], n["bs"], n["be"])
            emit({"source": a, "edge_kind": "/kythe/edge/defines", "target": sym, "fact_name": "/"})
    for o in occ:
        if not keep(o["file"]) or o["kind"] not in KYTHE_KIND:
            continue
        a = anchor(o["file"], o["s"], o["e"])
        sym = vname(sig(o["id"]), "", "rust")
        fact(sym, "/kythe/node/kind", KYTHE_KIND[o["kind"]].encode())
        ek = "/kythe/edge/defines/binding" if o["role"] == "def" else "/kythe/edge/ref"
        emit({"source": a, "edge_kind": ek, "target": sym, "fact_name": "/"})
    for c in calls:
        if not keep(c["file"]) or c["ckind"] not in FN_KINDS:
            continue  # constructions (EnumMember, Struct) and Unknown are not calls
        a = anchor(c["file"], c["s"], c["e"])
        emit({"source": a, "edge_kind": "/kythe/edge/ref/call",
              "target": vname(sig(c["callee"]), "", "rust"), "fact_name": "/"})
        emit({"source": a, "edge_kind": "/kythe/edge/childof",
              "target": vname(sig(c["caller"]), "", "rust"), "fact_name": "/"})
    return out


class KytheGraph:
    """The edges a Kythe serving table answers /xrefs from, read straight off the
    entries: reverse ref/call, ref and defines edges, childof, anchor locations."""

    def __init__(self, entries):
        self.loc = defaultdict(dict)
        self.rev = defaultdict(list)       # (edge kind, target sig) -> anchor keys
        self.childof = defaultdict(set)    # anchor key -> parent sigs
        for e in entries:
            src = e["source"]
            key = (src.get("path", ""), src.get("signature", ""))
            if "edge_kind" in e:
                tgt = e["target"].get("signature", "")
                if e["edge_kind"] == "/kythe/edge/childof":
                    self.childof[key].add(tgt)
                else:
                    self.rev[(e["edge_kind"], tgt)].append(key)
            elif e["fact_name"] in ("/kythe/loc/start", "/kythe/loc/end"):
                self.loc[key][e["fact_name"]] = int(base64.b64decode(e["fact_value"]))

    def span(self, key):
        l = self.loc[key]
        return l.get("/kythe/loc/start"), l.get("/kythe/loc/end")

    def defs(self, sig):
        return [(k, self.span(k)) for k in self.rev[("/kythe/edge/defines", sig)]]

    def line(self, caller, callee, kind):
        """{witness: [path@s..e]} for one claim line, asked through the graph.
        `charon-trait` holds dispatch calls ruff_charon points at the trait, not the
        method (its documented `kythe_target`): the graph cannot tell which method."""
        got = defaultdict(list)
        if kind in ("call", "dispatch"):
            targets = [(callee, "")]
            if kind == "dispatch":
                targets.append((callee.rsplit("::", 1)[0], "-trait"))
            for tgt, tag in targets:
                for k in self.rev[("/kythe/edge/ref/call", tgt)]:
                    if caller in self.childof.get(k, ()):
                        s, e = self.span(k)
                        w = "ra" if k[1].startswith("@ra:") else "charon"
                        got[w + tag].append(f"{k[0]}@{s}..{e}")
        else:
            bodies = [(k[0], sp) for k, sp in self.defs(caller)]
            for k in self.rev[("/kythe/edge/ref", callee)]:
                s, e = self.span(k)
                if any(p == k[0] and bs <= s and e <= be for p, (bs, be) in bodies):
                    got["ra" if k[1].startswith("@ra:") else "charon"].append(f"{k[0]}@{s}..{e}")
        return got


# ---------- main ----------

def line_col(root, path, s):
    text = open(os.path.join(root, path), "rb").read()
    n = text.count(b"\n", 0, s) + 1
    return n


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--root", required=True)
    ap.add_argument("--store", required=True)
    ap.add_argument("--ra", required=True)
    ap.add_argument("--claims", required=True)
    ap.add_argument("--charon-kythe", nargs="*", default=[])
    ap.add_argument("--out", required=True)
    args = ap.parse_args(argv)
    os.makedirs(args.out, exist_ok=True)

    rows, residual, defines = load_store(args.store)
    rows_by_subject = defaultdict(list)
    for c in rows:
        if len(c) >= 7:
            rows_by_subject[c[1]].append(c)
    nodes, calls, occ, macros, files = load_ra(args.ra)
    calls_by_caller = defaultdict(list)
    for c in calls:
        calls_by_caller[c["caller"]].append(c)
    occ_by_id = defaultdict(list)
    for o in occ:
        occ_by_id[o["id"]].append(o)
    ledger = load_ledger(args.root)
    join = Join(defines, nodes)
    claims = [(c + [""] * 6)[:6] for c in read_tsv(args.claims)]

    names = set()
    for c in claims:
        names.update([c[3], c[4]])
    join_names = {n: join(n) for n in sorted(names)}

    crates = ["crates/op-contracts/", "crates/op-services/", "crates/op-api/"]
    entries = []
    for p in args.charon_kythe:
        with open(p) as fh:
            entries.extend(json.loads(l) for l in fh if l.strip())
    n_charon = len(entries)
    entries.extend(ra_kythe(args.root, nodes, calls, occ, join_names, crates))
    with open(os.path.join(args.out, "kythe.json"), "w") as fh:
        for e in entries:
            fh.write(json.dumps(e, sort_keys=True) + "\n")
    graph = KytheGraph(entries)

    out_lines, per_claim, pins = [], defaultdict(list), []
    for row, r, kind, caller, callee, note in claims:
        cv, ce = charon_line(rows_by_subject, residual, defines, caller, callee, kind)
        rv, re_, hits = ra_line(join, calls_by_caller, occ_by_id, macros, caller, callee, kind,
                                lambda f: bool(calls) and f in files)
        kg = graph.line(caller, callee, kind)
        k_ch = "PRESENT" if kg.get("charon") else ("TRAIT-ONLY" if kg.get("charon-trait") else "-")
        k_ra = "PRESENT" if kg.get("ra") else "-"
        # The Kythe graph must say what the direct witnesses said (lossless conversion).
        consistent = ((k_ch != "-") == (cv == "PRESENT") or not args.charon_kythe) and \
                     ((k_ra == "PRESENT") == (rv == "PRESENT"))
        if cv == "PRESENT" and rv == "PRESENT":
            combined = "CORROBORATED"
        elif cv == "PRESENT" and rv == "ABSENT":
            combined = "DISPUTED-by-RA"
        elif cv == "PRESENT":
            combined = f"CHARON-ONLY (RA {rv})"
        elif rv == "PRESENT":
            combined = "EVIDENCED-by-RA"
        else:
            combined = f"UNWITNESSED (Charon {cv}, RA {rv})"
        out_lines.append([row, r, kind, caller, callee, cv, ce, rv, re_, k_ch, k_ra,
                          "yes" if consistent else "NO", combined, note])
        per_claim[row].append((r, cv, rv, combined, consistent))
        if rv == "PRESENT" and kind in ("call", "dispatch") and hits:
            h = hits[0]
            text = open(os.path.join(args.root, h["file"]), "rb").read()[h["s"]:h["e"]].decode()
            pins.append([callee, h["file"], str(line_col(args.root, h["file"], h["s"])), text])

    hdr = ["row", "R", "kind", "caller", "callee", "charon", "charon_evidence", "ra", "ra_evidence",
           "kythe_charon", "kythe_ra", "kythe_consistent", "combined", "note"]
    with open(os.path.join(args.out, "lines.tsv"), "w") as fh:
        fh.write("\t".join(hdr) + "\n")
        for l in out_lines:
            fh.write("\t".join(l) + "\n")

    with open(os.path.join(args.out, "claims.tsv"), "w") as fh:
        fh.write("row\tR\tledger_verdict\tcharon\tra\tcrosscheck\tkythe_consistent\tjoin_key\n")
        for row in sorted(per_claim, key=int):
            ls = per_claim[row]
            key, verdict = ledger.get(row, ("?", "?"))
            cvs = "+".join(sorted({x[1] for x in ls}))
            rvs = "+".join(sorted({x[2] for x in ls}))
            combos = {x[3] for x in ls}
            if any(c == "DISPUTED-by-RA" for c in combos):
                cc = "DOWNGRADE: DISPUTED-by-RA"
            elif combos == {"CORROBORATED"}:
                cc = "CORROBORATED (verdict unchanged)"
            elif all(c in ("EVIDENCED-by-RA", "CORROBORATED") for c in combos):
                cc = "EVIDENCED-by-RA (verdict and status unchanged)"
            else:
                cc = "PARTIAL: " + ", ".join(sorted(combos))
            kc = "yes" if all(x[4] for x in ls) else "NO"
            fh.write(f"{row}\t{ls[0][0]}\t{verdict}\t{cvs}\t{rvs}\t{cc}\t{kc}\t{key}\n")

    with open(os.path.join(args.out, "kythe_call_pins.tsv"), "w") as fh:
        fh.write("# callee-signature\tpath\tline\texpression (kythe_calls_check.py --corpus nexgen)\n")
        for p in pins:
            fh.write("\t".join(p) + "\n")

    joined = {n: how for n, (h, how) in join_names.items()}
    with open(os.path.join(args.out, "join.tsv"), "w") as fh:
        for n, (h, how) in join_names.items():
            fh.write(f"{n}\t{how}\t{h['id'] if h else '-'}\n")
    print(f"store rows {len(rows)}, residuals {len(residual)}; ra nodes {len(nodes)}, calls {len(calls)}, "
          f"occ {len(occ)}; kythe entries {len(entries)} (charon {n_charon}); claim lines {len(out_lines)}; "
          f"unjoined {sum(1 for v in joined.values() if v == 'UNJOINED')}", file=sys.stderr)


if __name__ == "__main__":
    main()
