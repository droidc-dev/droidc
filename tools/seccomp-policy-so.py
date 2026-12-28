#!/usr/bin/env python3
"""Reads an app seccomp filter out of an Android image's libseccomp_policy.so and prints the system
call numbers it allows, as "number name" lines (the format bionic-allowlist.py writes).

usage: seccomp-policy-so.py libseccomp_policy.so SYMBOL unistd.h [max-nr]
  SYMBOL     x86_64_app_filter, arm64_app_filter, ...
  unistd.h   a header with "#define __NR_name number" lines for that architecture

The array holds only the number checks: bionic puts the architecture check in front and a trap
behind. So the filter runs here with the call number in the accumulator, and running off the end
means trap."""
import re, struct, sys

def load(path, symbol):
    d = open(path, 'rb').read()
    assert d[:4] == b'\x7fELF' and d[4] == 2, 'not a 64-bit ELF'
    shoff, = struct.unpack_from('<Q', d, 0x28)
    shentsize, shnum = struct.unpack_from('<HH', d, 0x3a)
    secs = [struct.unpack_from('<IIQQQQIIQQ', d, shoff + i * shentsize) for i in range(shnum)]
    def at(vaddr):  # file offset of a virtual address
        for _, typ, _, addr, off, size, *_ in secs:
            if typ != 8 and addr <= vaddr < addr + size:
                return off + vaddr - addr
        raise SystemExit('address not in any section')
    for _, typ, _, _, off, size, link, _, _, entsize in secs:
        if typ not in (2, 11):  # SHT_SYMTAB, SHT_DYNSYM
            continue
        stroff = secs[link][4]
        for i in range(size // entsize):
            name, _, _, _, value, sz = struct.unpack_from('<IBBHQQ', d, off + i * entsize)
            if d[stroff + name:d.index(b'\0', stroff + name)].decode() == symbol:
                o = at(value)
                return [struct.unpack_from('<HBBI', d, o + 8 * j) for j in range(sz // 8)]
    raise SystemExit(f'no symbol {symbol}')

ALLOW = 0x7fff0000

def allowed(prog, nr):
    a, pc = nr, 0
    while pc < len(prog):
        code, jt, jf, k = prog[pc]
        pc += 1
        cls = code & 7
        if cls == 5:  # jump
            op = code & 0xf0
            if op == 0x00: pc += k; continue
            hit = {0x10: a == k, 0x20: a > k, 0x30: a >= k, 0x40: bool(a & k)}[op]
            pc += jt if hit else jf
        elif cls == 6:  # return
            return k == ALLOW
        elif code == 0x20:  # load the call number again
            assert k == 0, 'filter reads something other than the call number'
        else:
            raise SystemExit(f'instruction {code:#x} not handled')
    return False

prog = load(sys.argv[1], sys.argv[2])
names = {}
for line in open(sys.argv[3]):
    m = re.match(r'#define\s+__NR_(\w+)\s+(\d+)\s*$', line)
    if m: names.setdefault(int(m.group(2)), m.group(1))
for nr in range(int(sys.argv[4]) if len(sys.argv) > 4 else max(names) + 1):
    if allowed(prog, nr):
        print(nr, names.get(nr, '?'))
