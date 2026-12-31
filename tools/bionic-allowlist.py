#!/usr/bin/env python3
"""Write the system calls Android's app seccomp filter allows, as "number name" lines.

Reads bionic's own policy files (libc/SYSCALLS.TXT and libc/SECCOMP_*.TXT at one tag) and applies
the rule bionic's genseccomp.py states: allowed = SYSCALLS + ALLOWLIST_COMMON + ALLOWLIST_APP
minus BLOCKLIST_COMMON minus BLOCKLIST_APP. Everything else is trapped. Numbers come from the
C compiler's headers for the architecture.

usage: bionic-allowlist.py <dir with the TXT files> <arm64|x86_64> [C compiler]
"""
import re, subprocess, sys

ARCH_BITS = {'arm': 'lp32', 'x86': 'lp32', 'arm64': 'lp64', 'x86_64': 'lp64', 'riscv64': 'lp64'}

def names(path, arch):
    out = set()
    try:
        lines = open(path).read().splitlines()
    except FileNotFoundError:
        return out
    for line in lines:
        line = line.split('#')[0].strip()
        m = re.match(r'^(.*?\s+)?([A-Za-z0-9_|:]+)\s*\((.*)\)\s*(\S+)?$', line)  # Android 16 dropped the return type
        if not m:
            continue
        func, where = m.group(2), (m.group(4) or 'all')
        archs = where.split(',')
        if not ('all' in archs or arch in archs or ARCH_BITS[arch] in archs):
            continue
        # "name|alias:syscall": the system call is what follows the colon
        out.add(func.split(':')[1] if ':' in func else func.split('|')[0])
    return out

def numbers(cc):
    src = '#include <sys/syscall.h>\n'
    text = subprocess.run([cc, '-E', '-dM', '-'], input=src, capture_output=True, text=True, check=True).stdout
    defs = dict(re.findall(r'^#define (__NR\w+) (.+)$', text, re.M))
    def val(expr, depth=0):
        expr = expr.strip()
        if depth > 8: return None
        if re.fullmatch(r'\d+', expr): return int(expr)
        m = re.fullmatch(r'\(?\s*(__\w+)\s*\+\s*(\d+)\s*\)?', expr)
        if m and m.group(1) in defs:
            b = val(defs[m.group(1)], depth + 1)
            return None if b is None else b + int(m.group(2))
        if expr in defs: return val(defs[expr], depth + 1)
        return None
    return {k[5:]: v for k in defs if k.startswith('__NR_') and (v := val(defs[k])) is not None}

def main():
    d, arch = sys.argv[1], sys.argv[2]
    cc = sys.argv[3] if len(sys.argv) > 3 else {'arm64': 'aarch64-linux-gnu-gcc', 'x86_64': 'gcc'}[arch]
    allowed = names(f'{d}/SYSCALLS.TXT', arch) | names(f'{d}/SECCOMP_ALLOWLIST_COMMON.TXT', arch) | names(f'{d}/SECCOMP_ALLOWLIST_APP.TXT', arch)
    allowed -= names(f'{d}/SECCOMP_BLOCKLIST_COMMON.TXT', arch) | names(f'{d}/SECCOMP_BLOCKLIST_APP.TXT', arch)
    nr = numbers(cc)
    missing = sorted(n for n in allowed if n not in nr)
    for n in sorted(allowed - set(missing), key=lambda n: nr[n]):
        print(nr[n], n)
    if missing:
        print('no number for:', ' '.join(missing), file=sys.stderr)

main()
