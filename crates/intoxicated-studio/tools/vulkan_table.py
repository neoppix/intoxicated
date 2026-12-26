#!/usr/bin/env python3
"""Writes src/vulkan_table.rs from the Vulkan registry (vk.xml).

For each command that needs it: how many arguments go on the stack in the
System V convention, and which argument is the allocation callbacks. Commands
with floating point or structure arguments are listed on stderr: they are
written by hand in src/vulkan.rs."""
import sys, xml.etree.ElementTree as E
root = E.parse(sys.argv[1]).getroot()
flat, alias = {}, {}
kinds = {t.findtext('name') or t.get('name'): t.get('category') for t in root.iter('type')}
for c in root.iter('command'):
    if c.get('alias'): alias[c.get('name')] = c.get('alias'); continue
    if c.get('api') == 'vulkansc' or c.find('proto') is None: continue
    p = [q for q in c.findall('param') if q.get('api') != 'vulkansc']
    flat[c.findtext('proto/name')] = p
for a, b in alias.items():
    while b in alias: b = alias[b]
    if b in flat: flat[a] = flat[b]
out = []
for n in sorted(flat):
    p = flat[n]
    text = [''.join(q.itertext()) for q in p]
    if any(q.findtext('type') in ('float', 'double') or kinds.get(q.findtext('type')) in ('struct', 'union') for q, t in zip(p, text) if '*' not in t and '[' not in t):
        print(n, [' '.join(t.split()) for t in text], file=sys.stderr)
    alloc = next((i for i, q in enumerate(p) if q.findtext('type') == 'VkAllocationCallbacks'), None)
    if len(p) > 6 or alloc is not None:
        out.append(f'    ("{n}", {max(0, len(p) - 6)}, {"None" if alloc is None else f"Some({alloc})"}),')
print('// Written by tools/vulkan_table.py from vk.xml. Do not edit.\n')
print('/// (command, arguments beyond the sixth, index of the allocator).')
print(f'pub static TABLE: [(&str, u32, Option<u32>); {len(out)}] = [')
print('\n'.join(out)); print('];')
