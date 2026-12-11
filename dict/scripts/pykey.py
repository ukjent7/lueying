"""全拼 → 词典键，用词典自己的键集合做词表。

自己构造音节表再切分，会在「最小切分」和「实际切分」不一致时失败：
ai'guo'zhu'yi 不是 ai|guo|zhu|yi 的最小音节数解，但它才是词典里的键。
所以把词典所有键的音节拆出来当词表，用 DP 找「存在于词典里的切分」。
"""


def key_syllables(keyed):
    """从词典键里收集所有出现过的音节。"""
    out = set()
    for key in keyed:
        for s in key.split("'"):
            if s:
                out.add(s)
    return out


def to_key(pinyin, keyed, syllables=None, maxlen=None):
    """全拼串 → 词典键。只认词典里确实存在的键，不构造新键。

    判定必须直接对着 `keyed` 做：切分的**后缀不要求本身是键**。例如
    `keyed = {"ni'hao"}` 时，`ni` 和 `hao` 只是音节碎片，`hao` 不是独立键，
    但 `ni'hao` 就是 `nihao` 唯一对应的键。旧 DP 在每个位置都要求片段拼出的
    键存在于 `keyed`，于是这种词返回 None。

    同一拼写对应多个键时返回 None，交给 `all_keys` 逐个查；直接命中的整键
    优先（调用方传进来的拼写已经带撇号时同样只认整键）。

    `syllables` / `maxlen` 保留给已经预计算音节表的调用方；判定仍以 `keyed`
    本身为准，过期的缓存不会让一个真实存在的唯一键变成 None。
    """
    plain = pinyin.lower().replace(" ", "")
    if "'" in pinyin:
        return plain if plain in keyed else None
    if plain in keyed:
        return plain
    matches = [key for key in keyed if key.replace("'", "") == plain]
    return matches[0] if len(matches) == 1 else None


def all_keys(pinyin, keyed, syllables=None, maxlen=None, limit=8):
    """返回所有在词典里存在的切分键（最多 limit 个），用于多解时逐个查。"""
    plain = pinyin.lower().replace(" ", "")
    sylls = syllables if syllables is not None else key_syllables(keyed)
    ml = maxlen if maxlen is not None else (max(len(s) for s in sylls) if sylls else 6)
    n = len(plain)
    out = []

    def walk(i, acc):
        if len(out) >= limit:
            return
        if i == n:
            key = "'".join(acc)
            if key in keyed:
                out.append(key)
            return
        for L in range(1, min(ml, n - i) + 1):
            piece = plain[i:i + L]
            if piece in sylls:
                acc.append(piece)
                walk(i + L, acc)
                acc.pop()

    walk(0, [])
    return out
