"""全拼 → 词典键，用词典自己的键集合做词表。

自己构造音节表再切分，会在「最小切分」和「实际切分」不一致时失败：
ai'guo'zhu'yi 不是 ai|guo|zhu|yi 的最小音节数解，但它才是词典里的键。
所以把词典所有键的音节拆出来当词表，用 DP 找「存在于词典里的切分」。
"""
import collections


def key_syllables(keyed):
    """从词典键里收集所有出现过的音节。"""
    out = set()
    for key in keyed:
        for s in key.split("'"):
            if s:
                out.add(s)
    return out


def to_key(pinyin, keyed, syllables=None, maxlen=None):
    """全拼串 → 词典键。只认词典里确实存在的键，不构造新键。"""
    plain = pinyin.lower().replace(" ", "")
    if "'" in pinyin:
        cand = pinyin.lower().replace(" ", "")
        return cand if cand in keyed else None
    if plain in keyed:
        return plain
    sylls = syllables if syllables is not None else key_syllables(keyed)
    ml = maxlen if maxlen is not None else (max(len(s) for s in sylls) if sylls else 6)
    n = len(plain)
    # dp[i] = 从 i 到末尾能切成多少个合法键（截断到 2 就够判断歧义）
    best = [None] * (n + 1)
    ways = [0] * (n + 1)
    best[n] = []
    ways[n] = 1
    for i in range(n - 1, -1, -1):
        for L in range(1, min(ml, n - i) + 1):
            piece = plain[i:i + L]
            if piece not in sylls or best[i + L] is None:
                continue
            cand = [piece] + best[i + L]
            key = "'".join(cand)
            if key not in keyed:
                continue
            if best[i] is None:
                best[i] = cand
                ways[i] = ways[i + L]
            else:
                ways[i] = min(2, ways[i] + ways[i + L])
    if best[0] is None:
        return None
    if ways[0] > 1:
        # 多解：只接受其中恰好一个在词典桶里有期望词的情况，由调用方处理
        return None
    return "'".join(best[0])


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
