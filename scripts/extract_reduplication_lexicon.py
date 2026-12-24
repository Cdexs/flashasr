#!/usr/bin/env python3
"""Offline extractor for ZH / JA / KO / EN reduplication & mimetic protection lexicons.

Only extracts compact, deduplicated wordlists into `disfluency-rules.toml`.
Raw third-party dictionaries are NOT stored in or distributed with the repository.

Sources & licenses:
- Chinese:
  - fxsjy/jieba (`dict.txt`) — MIT License
  - pwxcoo/chinese-xinhua (`ci.json`, `idiom.json`) — MIT License
- Japanese:
  - EDRDG JMdict (`on-mim` tagged entries) — CC BY-SA 4.0 (attribution required;
    extracted wordlist only, no raw dictionary distributed)
- Korean:
  - lindera-morphology/mecab-ko-dic (`MAG.csv`, `IC.csv`) — Apache-2.0 License
- English:
  - Curated legitimate doubled/reduplicative word list (MIT/project-original)
"""

import argparse
import csv
import gzip
import json
import os
import re
import xml.etree.ElementTree as ET
from pathlib import Path


def is_han(ch: str) -> bool:
    cp = ord(ch)
    return 0x3400 <= cp <= 0x4DBF or 0x4E00 <= cp <= 0x9FFF


def is_all_han(s: str) -> bool:
    return bool(s) and all(is_han(c) for c in s)


def is_kana(ch: str) -> bool:
    cp = ord(ch)
    return 0x3040 <= cp <= 0x30FF or ch == "ー"


def is_hangul(ch: str) -> bool:
    cp = ord(ch)
    return 0xAC00 <= cp <= 0xD7AF


def has_consecutive_repeat(s: str) -> bool:
    return any(s[i] == s[i + 1] for i in range(len(s) - 1))


def has_unit_repeat(s: str) -> bool:
    n = len(s)
    if n < 2:
        return False
    if has_consecutive_repeat(s):
        return True
    if n >= 4:
        for l in (2, 3):
            for i in range(n - 2 * l + 1):
                if s[i : i + l] == s[i + l : i + 2 * l]:
                    return True
    return False


# Characters that represent real single-char stutters (pronouns/auxiliaries/function words)
# and must NEVER enter Chinese AA / AAB protection lists.
ZH_STUTTER_BLOCK = set(
    "我你他她它这那就也都再去要想把被给会能先又很太不没的了着过吗呢啊吧呀啦嘛哇哦喔噢呃嗯额唔"
)
# Extra characters whose AA form is almost always a stutter unless in an explicit fixed set
ZH_AA_EXTRA_BLOCK = set("是有在为和跟与或但而因所如若虽只才总刚还仍却最更已正将")
# Curated guaranteed high-frequency Chinese AA / ABB / AABB / ABAB core (always included)
ZH_AA_CORE = {
    "常常", "刚刚", "往往", "偏偏", "恰恰", "仅仅", "渐渐", "纷纷", "屡屡", "频频",
    "处处", "事事", "人人", "年年", "天天", "日日", "夜夜", "时时", "家家", "户户",
    "个个", "种种", "样样", "条条", "步步", "层层", "节节", "句句", "字字", "声声",
    "慢慢", "轻轻", "静静", "偷偷", "悄悄", "暗暗", "微微", "略略", "默默", "匆匆",
    "急急", "慌慌", "忙忙", "满满", "空空", "净净", "多多", "少少", "久久", "远远",
    "近近", "早早", "晚晚", "紧紧", "松松", "稳稳", "顺顺", "狠狠", "乖乖", "傻傻",
    "呆呆", "甜甜", "酸酸", "苦苦", "辣辣", "香香", "臭臭", "软软", "硬硬", "滑滑",
    "亮亮", "白白", "黑黑", "红红", "绿绿", "黄黄", "蓝蓝", "大大", "小小", "高高",
    "长长", "短短", "粗粗", "细细", "厚厚", "薄薄", "宽宽", "窄窄", "深深", "浅浅",
    "重重", "快快", "冷冷", "热热", "温温", "凉凉", "干干", "湿湿", "密密", "平平",
    "尖尖", "圆圆", "方方", "弯弯", "直直", "好好", "对对", "行行", "是是", "谢谢",
    "拜拜", "喂喂", "哈哈", "嘿嘿", "呵呵", "嘻嘻", "呜呜", "汪汪", "喵喵", "咩咩",
    "咯咯", "咕咕", "呱呱", "嘎嘎", "嘟嘟", "哗哗", "沙沙", "咚咚", "啪啪", "滴滴",
    "咔咔", "嗡嗡", "轰轰", "隆隆", "爸爸", "妈妈", "哥哥", "姐姐", "弟弟", "妹妹",
    "爷爷", "奶奶", "叔叔", "阿姨", "伯伯", "姑姑", "舅舅", "姥姥", "公公", "婆婆",
    "太太", "宝宝", "娃娃", "狗狗", "猫猫", "猪猪", "兔兔", "熊熊", "星星", "泡泡",
    "试试", "看看", "想想", "说说", "走走", "听听", "问问", "聊聊", "尝尝", "坐坐",
    "站站", "等等", "歇歇", "停停", "转转", "逛逛", "玩玩", "笑笑", "拍拍", "摸摸",
    "抱抱", "亲亲", "写写", "画画", "读读", "算算", "数数", "查查", "找找", "改改",
    "修修", "练练", "学学", "背背", "记记", "帮帮", "陪陪", "谈谈", "讲讲", "动动",
    "摇摇", "晃晃", "跳跳", "蹦蹦", "跑跑", "点点", "理理", "晾晾", "晒晒", "洗洗",
    "擦擦", "扫扫", "切切", "煮煮", "烤烤", "推推", "拉拉", "敲敲", "捏捏", "抖抖",
}
ZH_AA_CORE -= set("在")  # keep safe
ZH_ABB_CORE = {
    "金灿灿", "傻兮兮", "笑眯眯", "笑嘻嘻", "胖乎乎", "胖嘟嘟", "静悄悄", "白茫茫",
    "黑漆漆", "黑压压", "亮晶晶", "明晃晃", "热腾腾", "冷冰冰", "凉飕飕", "暖洋洋",
    "湿漉漉", "干巴巴", "酸溜溜", "甜丝丝", "苦巴巴", "辣乎乎", "香喷喷", "臭烘烘",
    "闹哄哄", "孤零零", "孤单单", "空荡荡", "沉甸甸", "轻飘飘", "雾蒙蒙", "灰蒙蒙",
    "灰溜溜", "水灵灵", "圆溜溜", "滑溜溜", "直挺挺", "硬邦邦", "软绵绵", "毛茸茸",
    "光秃秃", "乱糟糟", "白花花", "颤巍巍", "乐呵呵", "喜洋洋", "美滋滋", "羞答答",
    "急匆匆", "慢吞吞", "气呼呼", "怒冲冲", "兴冲冲", "红彤彤", "黄澄澄", "绿油油",
    "蓝汪汪", "粉扑扑", "黑黝黝", "脏兮兮", "臭哄哄", "潮乎乎", "粘糊糊", "圆滚滚",
    "胖墩墩", "瘦巴巴", "干瘪瘪", "紧巴巴", "松垮垮", "懒洋洋", "病恹恹", "惨兮兮",
}
ZH_ABAB_CORE = {
    "研究", "讨论", "商量", "休息", "考虑", "打扫", "收拾", "检查", "核对", "确认",
    "沟通", "交流", "体验", "感受", "观察", "学习", "练习", "活动", "放松", "冷静",
    "分析", "整理", "复习", "预习", "锻炼", "庆祝", "准备", "介绍", "了解", "安排",
    "咨询", "比较", "参考", "试探", "打听", "核实", "核查", "协调", "琢磨", "排查",
    "复核", "测试", "验证", "可以", "没有", "不是", "行吧", "好吧", "对呀",
}

JA_FILLER_BLOCK = {"えーと", "えっと", "ええと", "うーん", "あのー", "あのう", "まあ"}
JA_AA_CORE = {
    "いい", "おお", "ええ", "ああ", "うう", "ここ", "まま", "やや", "ただ", "ちち",
    "はは", "みみ", "もも", "なな", "ねね", "ほほ", "パパ", "ママ", "ココ", "モモ",
    "ナナ", "ネネ", "サラ", "人々", "様々", "色々", "時々", "段々", "益々", "所々",
    "次々", "続々", "徐々",
}

KO_FILLER_BLOCK = {"어", "음", "에", "아", "그", "저", "막", "좀", "어어", "음음", "에에", "아아"}
KO_CORE = {
    "반짝반짝", "두근두근", "살금살금", "엉금엉금", "싱글벙글", "아장아장", "뒤뚱뒤뚱",
    "멍멍", "야옹야옹", "꿀꿀", "삐약삐약", "쿵쿵", "빵빵", "씽씽", "팡팡", "톡톡",
    "콩콩", "살살", "솔솔", "쏙쏙", "씩씩", "줄줄", "술술", "꼴깍꼴깍", "째깍째깍",
    "보글보글", "지글지글", "바삭바삭", "말랑말랑", "따끈따끈", "시원시원", "깜짝깜짝",
}

EN_DOUBLE_STRONG = [
    "aye", "bang", "beep", "blah", "boo", "boom", "bye", "cha", "chin", "choo",
    "chop", "chirp", "cluck", "ding", "drip", "fifty", "frou", "ha", "had", "hear",
    "hee", "ho", "hubba", "hush", "knock", "mahi", "meow", "moo", "oink", "pooh",
    "quack", "rah", "that", "tsk", "tut", "woof", "yada", "yum",
]
EN_DOUBLE_WEAK = [
    "big", "bon", "can", "come", "cous", "far", "go", "good", "here", "little",
    "long", "many", "no", "now", "really", "run", "so", "stop", "there", "too",
    "very", "wait", "way", "well", "win",
]


def extract_zh(base: Path):
    jieba_freq = {}
    with open(base / "jieba_dict.txt", encoding="utf-8") as f:
        for line in f:
            parts = line.strip().split()
            if len(parts) >= 2 and is_all_han(parts[0]):
                try:
                    freq = int(parts[1])
                except ValueError:
                    continue
                if freq > jieba_freq.get(parts[0], 0):
                    jieba_freq[parts[0]] = freq

    xinhua_words = set()
    ci = json.load(open(base / "xinhua_ci.json", encoding="utf-8"))
    for row in ci:
        w = row.get("ci", "").strip()
        if is_all_han(w):
            xinhua_words.add(w)
    idiom = json.load(open(base / "xinhua_idiom.json", encoding="utf-8"))
    for row in idiom:
        w = row.get("word", "").strip()
        if is_all_han(w):
            xinhua_words.add(w)

    aa = set(ZH_AA_CORE)
    abb = set(ZH_ABB_CORE)
    aab = set()
    aabb = set()
    abab_weak = set(ZH_ABAB_CORE)

    # Pull validated patterns from jieba (high confidence by frequency or xinhua confirmation)
    for w, freq in jieba_freq.items():
        n = len(w)
        in_xh = w in xinhua_words
        if n == 2 and w[0] == w[1]:
            if w[0] not in ZH_STUTTER_BLOCK and w[0] not in ZH_AA_EXTRA_BLOCK:
                if freq >= 30 or (in_xh and freq >= 5):
                    aa.add(w)
        elif n == 3:
            if w[1] == w[2] and w[0] != w[1]:
                # Exclude pronouns + double? e.g. 我常常 (freq usually low), 他默默
                if w[0] not in ZH_STUTTER_BLOCK and (freq >= 5 or in_xh):
                    abb.add(w)
            elif w[0] == w[1] and w[0] != w[2]:
                if w[0] not in ZH_STUTTER_BLOCK and (freq >= 20 or (in_xh and freq >= 5)):
                    aab.add(w)
        elif n == 4:
            if w[0] == w[1] and w[2] == w[3] and w[0] != w[2]:
                if freq >= 3 or in_xh:
                    aabb.add(w)
            elif w[0:2] == w[2:4] and w[0] != w[1]:
                if freq >= 3 or in_xh:
                    abab_weak.add(w[0:2])

    # Also pull curated AABB/ABB from xinhua idioms/words
    for w in xinhua_words:
        n = len(w)
        if n == 3 and w[1] == w[2] and w[0] != w[1] and w[0] not in ZH_STUTTER_BLOCK:
            abb.add(w)
        elif n == 4 and w[0] == w[1] and w[2] == w[3] and w[0] != w[2]:
            aabb.add(w)

    # Final safety guard on AA: never allow core stutter chars
    aa = {w for w in aa if len(w) == 2 and w[0] == w[1] and w[0] not in ZH_STUTTER_BLOCK}
    # Cap overly rare AAB to keep file compact and avoid protecting random pronoun+noun combos
    abb = sorted(abb)
    aabb = sorted(aabb)
    aab = sorted(aab)
    aa = sorted(aa)
    abab_weak = sorted(abab_weak)
    return aa, aab, abb, aabb, abab_weak


def extract_ja(base: Path):
    strong = set(JA_AA_CORE)
    gz_path = base / "JMdict_e.gz"
    if gz_path.exists():
        with gzip.open(gz_path, "rb") as f:
            tree = ET.parse(f)
        root = tree.getroot()
        for entry in root.findall("entry"):
            is_on_mim = False
            for sense in entry.findall("sense"):
                for misc in sense.findall("misc"):
                    text = (misc.text or "").lower()
                    if "onomatopoeic" in text or "mimetic" in text or text == "on-mim":
                        is_on_mim = True
                        break
                if is_on_mim:
                    break
            if not is_on_mim:
                continue
            for reb in entry.findall("r_ele/reb"):
                w = (reb.text or "").strip()
                if 2 <= len(w) <= 8 and w not in JA_FILLER_BLOCK and all(is_kana(c) for c in w):
                    if has_unit_repeat(w):
                        strong.add(w)
            for keb in entry.findall("k_ele/keb"):
                w = (keb.text or "").strip()
                if 2 <= len(w) <= 8 and w not in JA_FILLER_BLOCK and has_unit_repeat(w):
                    strong.add(w)
    # Remove any accidental filler
    strong -= JA_FILLER_BLOCK
    return sorted(strong)


def extract_ko(base: Path):
    strong = set(KO_CORE)
    dic_dir = base / "mecab-ko-dic"
    for fname in ("MAG.csv", "IC.csv"):
        p = dic_dir / fname
        if not p.exists():
            continue
        with open(p, encoding="utf-8", errors="ignore") as f:
            reader = csv.reader(f)
            for row in reader:
                if not row:
                    continue
                w = row[0].strip()
                if not (2 <= len(w) <= 8) or not all(is_hangul(c) for c in w):
                    continue
                if w in KO_FILLER_BLOCK:
                    continue
                n = len(w)
                if (
                    (n == 2 and w[0] == w[1])
                    or (n == 3 and ((w[0] == w[1] and w[0] != w[2]) or (w[1] == w[2] and w[0] != w[1])))
                    or (n == 4 and ((w[0:2] == w[2:4]) or (w[0] == w[1] and w[2] == w[3])))
                    or (n == 6 and w[0:3] == w[3:6])
                ):
                    strong.add(w)
    strong -= KO_FILLER_BLOCK
    return sorted(strong)


def toml_array(name: str, items: list[str], per_line: int = 12) -> str:
    lines = [f"{name} = ["]
    for i in range(0, len(items), per_line):
        chunk = ", ".join(json.dumps(x, ensure_ascii=False) for x in items[i : i + per_line])
        lines.append(f"    {chunk},")
    lines.append("]")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--src-dir", required=True, type=Path)
    ap.add_argument("--out", required=True, type=Path)
    args = ap.parse_args()

    zh_aa, zh_aab, zh_abb, zh_aabb, zh_abab = extract_zh(args.src_dir)
    ja_strong = extract_ja(args.src_dir)
    ko_strong = extract_ko(args.src_dir)

    print(
        f"Extracted: zh_aa={len(zh_aa)} zh_aab={len(zh_aab)} zh_abb={len(zh_abb)} "
        f"zh_aabb={len(zh_aabb)} zh_abab={len(zh_abab)} "
        f"ja_strong={len(ja_strong)} ko_strong={len(ko_strong)} "
        f"en_strong={len(EN_DOUBLE_STRONG)} en_weak={len(EN_DOUBLE_WEAK)}"
    )

    header = """# disfluency-rules.toml — 多语种叠字 / 拟声拟态保护词表（PR-C）
#
# 本文件由 scripts/extract_reduplication_lexicon.py 离线提取生成，仅含精简词表，
# 不随包分发任何原始大词库；运行时 exe 同级存在同名文件则优先加载覆盖。
#
# 数据来源与许可归属（仅提取词表项）：
# - 中文：fxsjy/jieba dict.txt (MIT)、pwxcoo/chinese-xinhua ci.json & idiom.json (MIT)
# - 日文：EDRDG JMdict `on-mim` 拟声拟态词标签 (CC BY-SA 4.0, https://www.edrdg.org/edrdg/licence.html)
# - 韩文：lindera-morphology/mecab-ko-dic MAG.csv & IC.csv (Apache-2.0)
# - 英文：项目整理合法英文叠词列表（强保护 vs 无停顿弱保护）
#
# 分级说明：
# - strong（强保护）：固有叠词 / 拟声拟态词（如 金灿灿/傻兮兮/キラキラ/반짝반짝/had had），
#   无停顿与轻微停顿下均不折叠；仅跨标点/口水词桥接时仍按重说规则处理。
# - weak（弱保护）：可叠用动词 / 强调副词（如 研究研究/讨论讨论/very very/so so），
#   仅无停顿且无口水词桥接时保护；明显停顿/逗号/口水词桥接时仍视为结巴折叠。
"""
    sections = [
        header,
        "[zh]",
        toml_array("aa_strong", zh_aa, 14),
        toml_array("aab_strong", zh_aab, 10),
        toml_array("abb_strong", zh_abb, 10),
        toml_array("aabb_strong", zh_aabb, 8),
        toml_array("abab_weak", zh_abab, 12),
        "",
        "[ja]",
        toml_array("strong", ja_strong, 10),
        "",
        "[ko]",
        toml_array("strong", ko_strong, 10),
        "",
        "[en]",
        toml_array("double_strong", sorted(EN_DOUBLE_STRONG), 12),
        toml_array("double_weak", sorted(EN_DOUBLE_WEAK), 12),
        "",
    ]
    args.out.write_text("\n".join(sections), encoding="utf-8")
    print(f"Wrote {args.out} ({args.out.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
