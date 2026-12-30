"""Copies the kerning of ASCII letters into the bundled fonts and lets Chinese
marks which follow each other share their blank halves, as browsers do.

egui reads the plain `kern` table only, while Noto Sans CJK keeps its pairs in
GPOS. Run with fontTools after the fonts were cut from a new release:

    python3 assets/kern.py <NotoSansCJK-Regular.ttc> <NotoSansCJK-Bold.ttc>
"""

import sys
from pathlib import Path

from fontTools.ttLib import TTFont, newTable
from fontTools.ttLib.tables._k_e_r_n import KernTable_format_0

CLOSING, OPENING = "，。、）】》」』”’", "（【《「『“‘"
LETTERS = [chr(c) for c in range(0x21, 0x7F)]


def pairs(font):
    """Advance change per pair of characters, zero left out."""
    cmap, table = font.getBestCmap(), font["GPOS"].table
    script = next(s.Script for s in table.ScriptList.ScriptRecord if s.ScriptTag == "latn")
    records = [table.FeatureList.FeatureRecord[i] for i in script.DefaultLangSys.FeatureIndex]
    lookups = [i for r in records if r.FeatureTag == "kern" for i in r.Feature.LookupListIndex]
    parts = []
    for i in lookups:
        for part in table.LookupList.Lookup[i].SubTable:
            parts.append(getattr(part, "ExtSubTable", part))

    def advance(left, right):
        for part in parts:
            if part.LookupType != 2 or left not in part.Coverage.glyphs:
                continue
            if part.Format == 1:
                rows = part.PairSet[part.Coverage.glyphs.index(left)].PairValueRecord
                row = next((r for r in rows if r.SecondGlyph == right), None)
                if row is None:
                    continue
            else:
                first = part.ClassDef1.classDefs.get(left, 0)
                row = part.Class1Record[first].Class2Record[part.ClassDef2.classDefs.get(right, 0)]
            return getattr(row.Value1, "XAdvance", 0) if row.Value1 else 0
        return 0

    found = {(a, b): advance(cmap[ord(a)], cmap[ord(b)]) for a in LETTERS for b in LETTERS}
    return {pair: value for pair, value in found.items() if value}


for source, name in zip(sys.argv[1:3], ["ui-font.ttf", "ui-bold.otf"]):
    path = Path(__file__).with_name(name)
    # The third face of the collection is the simplified Chinese one.
    found = pairs(TTFont(source, fontNumber=2))
    for left in CLOSING + OPENING:
        for right in OPENING if left in OPENING else CLOSING + OPENING:
            found[left, right] = -500
    font = TTFont(path)
    cmap = font.getBestCmap()
    kern = KernTable_format_0(False)
    kern.version, kern.coverage, kern.tupleIndex = 0, 1, None
    kern.kernTable = {(cmap[ord(a)], cmap[ord(b)]): value for (a, b), value in found.items()}
    font["kern"] = newTable("kern")
    font["kern"].version, font["kern"].kernTables = 0, [kern]
    font.save(path)
    print(name, len(found), "pairs", path.stat().st_size, "bytes")
