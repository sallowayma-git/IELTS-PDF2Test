#!/usr/bin/env python3
"""Generate the public rule-engine recognition benchmark.

All passage and question text is original; only the instruction wording and page
layout imitate real IELTS papers. Output is deterministic:

    python3 scripts/recognition/generate-rule-benchmark.py

writes fixtures/rule-benchmark/{*.pdf,*.docx,manifest.json}.
Requires reportlab and python-docx.
"""
from __future__ import annotations

import datetime
import io
import json
import zipfile
from pathlib import Path
from xml.sax.saxutils import escape

from reportlab import rl_config
from reportlab.lib import colors
from reportlab.lib.pagesizes import A4
from reportlab.lib.styles import ParagraphStyle
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.cidfonts import UnicodeCIDFont
from reportlab.platypus import (BaseDocTemplate, Flowable, Frame, PageBreak,
                                PageTemplate, Paragraph, Spacer, Table, TableStyle)

rl_config.invariant = 1
pdfmetrics.registerFont(UnicodeCIDFont("STSong-Light"))

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "fixtures" / "rule-benchmark"

# --------------------------------------------------------------------------
# Original passages
# --------------------------------------------------------------------------
ORCHARD = ("The Return of the City Orchard", [
    "For most of the twentieth century, fruit trees were regarded as a nuisance in city streets. Falling fruit attracted wasps, stained pavements and created work for cleaning crews, so planting officers preferred ornamental species that produced nothing edible.",
    "That attitude began to change in the port town of Halvik in 1994, when a retired surveyor named Ingrid Sorel asked permission to graft old apple varieties onto ornamental crab trees beside a disused rail line. The council agreed on condition that volunteers would collect any windfall.",
    "The grafts took well. Within six years the rail corridor supported more than forty varieties, several of which had not been sold commercially since the 1930s. Schools used the trees for lessons on pollination, and a small cider cooperative paid a modest fee for surplus fruit.",
    "Critics pointed out that urban soil often contains lead and other residues. A university team tested fruit from twelve sites over three seasons and found that concentrations in the flesh were far below statutory limits, although unwashed skins sometimes carried traffic dust.",
    "Maintenance has proved harder than planting. Pruning requires training, and several projects elsewhere collapsed after their founders moved away. Halvik responded by appointing a part-time orchard warden and by publishing a calendar that tells residents which tasks fall due each month.",
    "Economists who have studied the scheme argue that the harvest itself is of little value. The larger return, in their view, comes from the hours residents spend outdoors together and from a measurable fall in complaints about litter along the corridor.",
    "Today more than sixty towns send delegations to Halvik each autumn. Sorel, now in her eighties, advises them to begin with a single row of trees and a list of named people willing to look after it.",
])
TIDES = ("Reading the Tides", [
    "Coastal peoples predicted tides long before anyone could explain them. Harbour masters kept private tables, often guarded as family property, which linked the height of the water to the age of the moon.",
    "The first widely printed tables appeared in the seventeenth century. They were accurate for the port where they had been compiled but badly wrong a short distance along the coast, where the shape of the seabed delayed the flow.",
    "Mathematicians later showed that a tide can be treated as the sum of many regular waves, each driven by a particular motion of the Earth, moon or sun. Measuring a harbour for a full year was enough to estimate the strength of each wave there.",
    "Adding the waves by hand took weeks. A brass machine built in 1872 did the work with pulleys and a single wire, drawing a year of predictions in an afternoon. Similar machines remained in service until electronic computers replaced them.",
    "Wind and air pressure still disturb every forecast. A deep storm can raise the sea by more than a metre above the predicted level, which is why modern services combine astronomical tables with weather models.",
    "Sailors nevertheless continue to carry printed tables. They are cheap, they need no battery, and an experienced skipper knows how far the real water is likely to differ from the figure on the page.",
])

# --------------------------------------------------------------------------
# Block helpers
# --------------------------------------------------------------------------
def H(t): return ("h", t)
def P(t): return ("p", t)
def B(t): return ("b", t)          # bold line (instruction / title)
def Q(t): return ("q", t)          # question line
def O(t): return ("o", t)          # option line (indented)
def BOX(lines): return ("box", lines)
def TAB(rows): return ("table", rows)
def FLOW(steps): return ("flow", steps)
def DIAG(labels): return ("diagram", labels)
def MAP(letters, names): return ("map", (letters, names))
def BR(): return ("br", None)
def COLS2(): return ("cols2", None)
def GAP(): return ("gap", None)


def passage(which, labelled=False, number=1, limit=None):
    title, paras = which
    out = [H(f"READING PASSAGE {number}"),
           P(f"You should spend about 20 minutes on Questions based on Reading Passage {number} below."),
           B(title)]
    for i, text in enumerate(paras[:limit]):
        out.append(P(f"{chr(65 + i)}  {text}" if labelled else text))
    return out


def grp(start, end, task, options=None):
    g = {"start": start, "end": end, "taskType": task}
    if options:
        g["optionLabels"] = list(options)
    return g


def letters(last):
    return [chr(c) for c in range(65, ord(last) + 1)]


ROMAN = ["i", "ii", "iii", "iv", "v", "vi", "vii", "viii", "ix", "x"]


def tfng_rubric(a, b, n=1, yn=False, dash="–"):
    yes, no = ("YES", "NO") if yn else ("TRUE", "FALSE")
    what = "claims of the writer" if yn else "information given"
    return [
        B(f"Questions {a}{dash}{b}"),
        P(f"Do the following statements agree with the {what} in Reading Passage {n}?"),
        P(f"In boxes {a}{dash}{b} on your answer sheet, write"),
        O(f"{yes} if the statement agrees with the {'views of the writer' if yn else 'information'}"),
        O(f"{no} if the statement contradicts the {'views of the writer' if yn else 'information'}"),
        O("NOT GIVEN if " + ("it is impossible to say what the writer thinks about this" if yn else "there is no information on this")),
    ]


TFNG_ITEMS = [
    "City planners once avoided trees that produced edible fruit.",
    "Ingrid Sorel had previously worked as a teacher.",
    "The council set a condition before allowing the grafting.",
    "All of the grafted varieties are now sold in shops.",
    "Lead levels in the fruit flesh exceeded legal limits.",
    "Halvik employs someone to look after the orchard.",
]


def numbered(items, start=1, style="{n} {t}"):
    return [Q(style.format(n=start + i, t=t)) for i, t in enumerate(items)]


cases: list[dict] = []


def case(file, blocks, groups, answers=None, snippets=(), modality="reading",
         passage_snippets=(), **extra):
    cases.append(dict(file=file, modality=modality, blocks=blocks, groups=groups,
                      answers=answers or {}, snippets=list(snippets),
                      passageSnippets=list(passage_snippets), extra=extra))


def key(lines, title="Answer Key"):
    return [BR(), H(title)] + [Q(x) for x in lines]


def key_lines(blocks):
    """Lines of the trailing answer key, for leak detection."""
    for i, (kind, val) in enumerate(blocks):
        if kind == "h" and val in ("Answer Key", "参考答案"):
            return [v for k, v in blocks[i + 1:] if k == "q"]
        if kind == "tight":
            return val[1:]
    return []


ORCH_SNIPS = ["planting officers preferred ornamental species", "appointing a part-time orchard warden"]

# r01 TFNG
ans = ["TRUE", "NOT GIVEN", "TRUE", "FALSE", "FALSE"]
case("r01-tfng.pdf",
     passage(ORCHARD) + tfng_rubric(1, 5) + numbered(TFNG_ITEMS[:5]) +
     key([f"{i + 1}. {a}" for i, a in enumerate(ans)]),
     [grp(1, 5, "true_false_not_given")],
     {str(i + 1): a for i, a in enumerate(ans)},
     TFNG_ITEMS[:5], passage_snippets=ORCH_SNIPS)

# r02 YNNG with "1." numbering
YN_ITEMS = ["Urban fruit growing deserves more public support than it receives.",
            "The cider cooperative should have paid a higher fee.",
            "Maintaining an orchard is more difficult than planting one.",
            "The harvest is the chief benefit of the Halvik scheme."]
case("r02-ynng.pdf",
     passage(ORCHARD, number=3) + tfng_rubric(27, 30, 3, yn=True) + numbered(YN_ITEMS, 27, "{n}. {t}") +
     key(["27 NOT GIVEN", "28 NOT GIVEN", "29 YES", "30 NO"]),
     [grp(27, 30, "yes_no_not_given")],
     {"27": "NOT GIVEN", "28": "NOT GIVEN", "29": "YES", "30": "NO"},
     YN_ITEMS, passage_snippets=ORCH_SNIPS)

# r03-r06 MCQ option variants
MCQ = [
    ("Why did planting officers prefer ornamental trees?",
     ["They grew more quickly.", "They created less cleaning work.", "They were cheaper to buy.", "They attracted more birds."], "B"),
    ("What did the council require of volunteers?",
     ["to pay for the grafts", "to fence the rail line", "to gather fallen fruit", "to teach in schools"], "C"),
    ("What did the university team conclude about the fruit?",
     ["It was safe to eat after washing.", "It contained too much lead.", "It tasted better than shop fruit.", "It should be tested every month."], "A"),
]


def mcq_block(first, qstyle, ostyle, one_line=False, dash="–"):
    last = first + len(MCQ) - 1
    out = [B(f"Questions {first}{dash}{last}"),
           P("Choose the correct letter, A, B, C or D."),
           P(f"Write the correct letter in boxes {first}{dash}{last} on your answer sheet.")]
    for i, (stem, opts, _) in enumerate(MCQ):
        out.append(Q(qstyle.format(n=first + i, t=stem)))
        rendered = [ostyle.format(l="ABCD"[j], t=o) for j, o in enumerate(opts)]
        out += [O("    ".join(rendered))] if one_line else [O(x) for x in rendered]
    return out


for name, first, qs, os_, one in [
    ("r03-mcq-dot.pdf", 1, "{n} {t}", "{l}. {t}", False),
    ("r04-mcq-paren.pdf", 6, "{n}) {t}", "{l}) {t}", False),
    ("r05-mcq-bracketed.pdf", 14, "({n}) {t}", "({l}) {t}", False),
    ("r06-mcq-bare-oneline.pdf", 1, "{n} {t}", "{l} {t}", True),
]:
    snips = [m[0] for m in MCQ]
    if not one:
        snips.append(MCQ[0][1][1])
    else:
        snips += ["They created less cleaning work.", "They attracted more birds."]
    case(name, passage(ORCHARD) + mcq_block(first, qs, os_, one) +
         key([f"{first + i} {m[2]}" for i, m in enumerate(MCQ)]),
         [grp(first, first + 2, "single_choice", "ABCD")],
         {str(first + i): m[2] for i, m in enumerate(MCQ)},
         snips, passage_snippets=ORCH_SNIPS)

# r07 choose TWO
TWO = ["Schools used the trees in lessons.", "Fruit was exported abroad.", "A cooperative bought spare fruit.",
       "The railway reopened.", "House prices doubled."]
case("r07-choose-two.pdf",
     passage(ORCHARD, number=2) +
     [B("Questions 21 and 22"), P("Choose TWO letters, A–E."),
      P("Write the correct letters in boxes 21 and 22 on your answer sheet."),
      P("Which TWO developments followed the success of the grafts?")] +
     [O(f"{l}  {t}") for l, t in zip("ABCDE", TWO)] +
     key(["21/22 A, C (in either order)"]),
     [grp(21, 22, "multiple_choice", "ABCDE")],
     {"21&22": ["A", "C"]},
     ["Which TWO developments followed", TWO[2]], passage_snippets=ORCH_SNIPS)

# r08 choose THREE
THREE = ["Pruning needs trained people.", "Some projects failed when founders left.", "Trees die within six years.",
         "A warden has been appointed.", "Residents must pay a tax.", "A monthly task calendar is published.",
         "Planting is forbidden near roads."]
case("r08-choose-three.pdf",
     passage(ORCHARD) +
     [B("Questions 1–3"), P("Choose THREE letters, A–G."),
      P("Which THREE of the following statements about looking after orchards are made in the passage?")] +
     [O(f"{l}  {t}") for l, t in zip("ABCDEFG", THREE)] +
     key(["1-3 ABD"]),
     [grp(1, 3, "multiple_choice", "ABCDEFG")],
     {"1&2&3": ["A", "B", "D"]},
     ["Which THREE of the following", THREE[6]], passage_snippets=ORCH_SNIPS)

# r09 matching headings
HEADS = ["A request that started it all", "Why fruit was unwelcome", "Early signs of success",
         "The question of contamination", "Keeping the work going", "Where the real value lies",
         "Advice for imitators", "A legal dispute", "The price of cider", "Choosing a soil"]
head_ans = ["ii", "i", "iii", "iv", "v", "vi", "vii"]
case("r09-headings.pdf",
     [B("Questions 14–20"), P("Reading Passage 2 has seven paragraphs, A–G."),
      P("Choose the correct heading for each paragraph from the list of headings below."),
      P("Write the correct number, i–x, in boxes 14–20 on your answer sheet."),
      BOX(["List of Headings"] + [f"{r}  {h}" for r, h in zip(ROMAN, HEADS)])] +
     [Q(f"{14 + i} Paragraph {l}") for i, l in enumerate("ABCDEFG")] +
     [BR()] + passage(ORCHARD, labelled=True, number=2) +
     key([f"{14 + i} {r}" for i, r in enumerate(head_ans)]),
     [grp(14, 20, "matching_headings", ROMAN)],
     {str(14 + i): r for i, r in enumerate(head_ans)},
     [HEADS[0], HEADS[9]], passage_snippets=ORCH_SNIPS)

# r10 matching information
INFO = ["a reference to safety testing", "the reason trees were once unpopular", "advice given to visitors",
        "an example of income from the fruit", "mention of a paid position"]
case("r10-matching-info.pdf",
     passage(ORCHARD, labelled=True, number=2) +
     [B("Questions 14–18"), P("Reading Passage 2 has seven paragraphs, A–G."),
      P("Which paragraph contains the following information?"),
      P("Write the correct letter, A–G, in boxes 14–18 on your answer sheet.")] +
     numbered(INFO, 14) + key(["14 D", "15 A", "16 G", "17 C", "18 E"]),
     [grp(14, 18, "matching_information", letters("G"))],
     {"14": "D", "15": "A", "16": "G", "17": "C", "18": "E"},
     INFO, passage_snippets=ORCH_SNIPS)

# r11 matching features
FEAT = ["showed that the fruit flesh was safe", "first proposed grafting beside the railway",
        "believes the social benefit outweighs the harvest", "recommends starting on a small scale"]
PEOPLE = ["A  Ingrid Sorel", "B  the university team", "C  the economists", "D  the orchard warden"]


def features_block(a, dash="–"):
    b = a + len(FEAT) - 1
    return ([B(f"Questions {a}{dash}{b}"),
             P(f"Look at the following statements (Questions {a}{dash}{b}) and the list of people below."),
             P("Match each statement with the correct person or group, A, B, C or D."),
             P(f"Write the correct letter, A, B, C or D, in boxes {a}{dash}{b} on your answer sheet."),
             P("NB You may use any letter more than once.")] +
            numbered(FEAT, a) + [BOX(["List of People"] + PEOPLE)])


case("r11-matching-features.pdf",
     passage(ORCHARD) + features_block(1) + key(["1 B", "2 A", "3 C", "4 A"]),
     [grp(1, 4, "matching_features", "ABCD")], {"1": "B", "2": "A", "3": "C", "4": "A"},
     FEAT + ["Ingrid Sorel"], passage_snippets=ORCH_SNIPS)

# r12 sentence endings
STEMS = ["Early printed tide tables", "A year of harbour measurements", "The brass machine of 1872", "A deep storm"]
ENDS = ["could raise the sea well above the forecast.", "allowed each wave to be estimated.",
        "failed a short way along the coast.", "was powered by steam.", "drew a year of predictions quickly.",
        "replaced the need for moon records.", "was owned by a single family."]
case("r12-sentence-endings.pdf",
     passage(TIDES) +
     [B("Questions 1–4"), P("Complete each sentence with the correct ending, A–G, below."),
      P("Write the correct letter, A–G, in boxes 1–4 on your answer sheet.")] +
     numbered(STEMS) + [BOX([f"{l}  {t}" for l, t in zip("ABCDEFG", ENDS)])] +
     key(["1 C", "2 B", "3 E", "4 A"]),
     [grp(1, 4, "matching_sentence_endings", letters("G"))], {"1": "C", "2": "B", "3": "E", "4": "A"},
     STEMS + [ENDS[3]], passage_snippets=["Harbour masters kept private tables"])

# r13 sentence completion
case("r13-sentence-completion.pdf",
     passage(TIDES) +
     [B("Questions 5–8"), P("Complete the sentences below."),
      P("Choose NO MORE THAN TWO WORDS from the passage for each answer."),
      P("Write your answers in boxes 5–8 on your answer sheet."),
      Q("5  Harbour masters often treated their tables as ……………… ."),
      Q("6  Early tables went wrong because of the shape of the ……………… ."),
      Q("7  The 1872 machine used pulleys and a single ……………… ."),
      Q("8  Modern services add ……………… to astronomical tables.")] +
     key(["5 family property", "6 seabed", "7 wire", "8 weather models"]),
     [grp(5, 8, "sentence_completion")],
     {"5": "family property", "6": "seabed", "7": "wire", "8": "weather models"},
     ["Harbour masters often treated their tables as", "Modern services add"],
     passage_snippets=["Harbour masters kept private tables"])

# r14 summary without bank, (27)____
case("r14-summary.pdf",
     passage(TIDES, number=3) +
     [B("Questions 27–30"), P("Complete the summary below."),
      P("Choose ONE WORD ONLY from the passage for each answer."),
      P("Write your answers in boxes 27–30 on your answer sheet."),
      B("Predicting the sea"),
      P("The first tables related water height to the age of the (27)________ . Later, scientists described a tide as a combination of regular (28)________ . A machine made of (29)________ could add them quickly, but even today a severe (30)________ can upset the forecast.")] +
     key(["27 moon", "28 waves", "29 brass", "30 storm"]),
     [grp(27, 30, "summary_completion")], {"27": "moon", "28": "waves", "29": "brass", "30": "storm"},
     ["Predicting the sea", "The first tables related water height to the age of the"],
     passage_snippets=["Harbour masters kept private tables"])

# r15 summary with word bank
BANK = ["A  battery", "B  moon", "C  price", "D  skipper", "E  seabed", "F  storm", "G  wire", "H  harbour", "I  brass"]
case("r15-summary-bank.pdf",
     passage(TIDES) +
     [B("Questions 9–12"), P("Complete the summary using the list of words, A–I, below."),
      P("Write the correct letter, A–I, in boxes 9–12 on your answer sheet."),
      P("Printed tables remain popular because they need no 9 ________ . An expert 10 ________ can judge the likely error, although a 11 ________ may raise the water sharply and the shape of the 12 ________ delays the flow."),
      BOX(BANK)] +
     key(["9 A", "10 D", "11 F", "12 E"]),
     [grp(9, 12, "summary_completion", letters("I"))], {"9": "A", "10": "D", "11": "F", "12": "E"},
     ["Printed tables remain popular", "skipper"], passage_snippets=["Harbour masters kept private tables"])

# r16 notes
case("r16-notes.pdf",
     passage(ORCHARD) +
     [B("Questions 1–5"), P("Complete the notes below."),
      P("Choose ONE WORD AND/OR A NUMBER from the passage for each answer."),
      P("Write your answers in boxes 1–5 on your answer sheet."),
      B("The Halvik orchard"),
      P("Beginnings"),
      Q("• permission requested in 1 ……………"),
      Q("• old apple varieties grafted beside a disused 2 …………… line"),
      P("Results"),
      Q("• more than 3 …………… varieties within six years"),
      Q("• surplus fruit bought by a 4 …………… cooperative"),
      Q("• a part-time 5 …………… now manages the work")] +
     key(["1 1994", "2 rail", "3 forty", "4 cider", "5 warden"]),
     [grp(1, 5, "note_completion")], {"1": "1994", "2": "rail", "3": "forty", "4": "cider", "5": "warden"},
     ["The Halvik orchard", "old apple varieties grafted beside a disused"], passage_snippets=ORCH_SNIPS)

# r17 table
case("r17-table.pdf",
     passage(TIDES) +
     [B("Questions 6–9"), P("Complete the table below."),
      P("Choose ONE WORD ONLY from the passage for each answer."),
      TAB([["Period", "Tool", "Weakness"],
           ["before printing", "private 6 ………", "shared only within families"],
           ["1600s", "printed lists", "wrong along the 7 ………"],
           ["1872", "brass machine with a 8 ………", "slower than computers"],
           ["today", "tables plus weather models", "disturbed by 9 ………"]])] +
     key(["6 tables", "7 coast", "8 wire", "9 wind"]),
     [grp(6, 9, "table_completion")], {"6": "tables", "7": "coast", "8": "wire", "9": "wind"},
     ["before printing", "shared only within families", "disturbed by"],
     passage_snippets=["Harbour masters kept private tables"])

# r18 flow chart
case("r18-flowchart.pdf",
     passage(TIDES) +
     [B("Questions 10–13"), P("Complete the flow-chart below."),
      P("Choose NO MORE THAN TWO WORDS from the passage for each answer."),
      B("Making a tide prediction"),
      FLOW(["Measure the harbour for a full 10 ………",
            "Estimate the strength of each regular 11 ………",
            "Add the waves using a machine or 12 ………",
            "Adjust the result with a 13 ……… model"])] +
     key(["10 year", "11 wave", "12 computer", "13 weather"]),
     [grp(10, 13, "flowchart_completion")], {"10": "year", "11": "wave", "12": "computer", "13": "weather"},
     ["Making a tide prediction", "Estimate the strength of each regular"],
     passage_snippets=["Harbour masters kept private tables"])

# r19 diagram
case("r19-diagram.pdf",
     passage(TIDES) +
     [B("Questions 1–3"), P("Label the diagram below."),
      P("Choose ONE WORD ONLY from the passage for each answer."),
      B("A tide-predicting machine"),
      DIAG(["1 ………", "2 ………", "3 ………"])] +
     key(["1 pulley", "2 wire", "3 pen"]),
     [grp(1, 3, "diagram_label_completion")], {"1": "pulley", "2": "wire", "3": "pen"},
     ["A tide-predicting machine"], passage_snippets=["Harbour masters kept private tables"])

# r20 short answer + single "Question 40"
SHORT = ["What did harbour masters link to the height of the water?",
         "In which century were tables first widely printed?",
         "What replaced the mechanical predictors?"]
case("r20-short-answer.pdf",
     passage(TIDES, number=3) +
     [B("Questions 37–39"), P("Answer the questions below."),
      P("Choose NO MORE THAN THREE WORDS AND/OR A NUMBER from the passage for each answer.")] +
     numbered(SHORT, 37) +
     [B("Question 40"), P("Choose the correct letter, A, B, C or D."),
      Q("40  Which is the best title for Reading Passage 3?"),
      O("A  A history of harbour families"), O("B  Forecasting the tide, past and present"),
      O("C  Why storms cannot be predicted"), O("D  The decline of printed books")] +
     key(["37 age of moon", "38 seventeenth", "39 electronic computers", "40 B"]),
     [grp(37, 39, "short_answer"), grp(40, 40, "single_choice", "ABCD")],
     {"37": "age of moon", "38": "seventeenth", "39": "electronic computers", "40": "B"},
     SHORT, passage_snippets=["Harbour masters kept private tables"])

# r21 two columns
case("r21-two-columns.pdf",
     [COLS2()] + passage(ORCHARD) + [GAP()] + tfng_rubric(1, 4) + numbered(TFNG_ITEMS[:4]) + [GAP(),
      B("Questions 5–7"), P("Complete the sentences below."),
      P("Choose ONE WORD ONLY from the passage for each answer."),
      Q("5  Sorel had once been employed as a ………… ."),
      Q("6  The trees were used to teach about ………… ."),
      Q("7  A part-time ………… was appointed.")],
     [grp(1, 4, "true_false_not_given"), grp(5, 7, "sentence_completion")], {},
     TFNG_ITEMS[:4] + ["Sorel had once been employed as a", "The trees were used to teach about"],
     passage_snippets=ORCH_SNIPS)

# r22 wrapped instructions + lower/title-case headings
case("r22-wrapped-case.pdf",
     passage(ORCHARD) +
     [P("questions 1-4"),
      P("Do the following statements agree with the"), P("information given in Reading Passage 1? In"),
      P("boxes 1-4 on your answer sheet, write TRUE if"), P("the statement agrees with the information,"),
      P("FALSE if the statement contradicts it, or NOT"), P("GIVEN if there is no information on this.")] +
     numbered(TFNG_ITEMS[:4]) + [GAP(),
      P("Questions 5 to 7"), P("Complete the sentences below. Choose NO MORE THAN"),
      P("TWO WORDS from the passage for each answer."),
      Q("5  Sorel had once been employed as a ………… ."),
      Q("6  The trees were used to teach about ………… ."),
      Q("7  A part-time ………… was appointed.")],
     [grp(1, 4, "true_false_not_given"), grp(5, 7, "sentence_completion")], {},
     TFNG_ITEMS[:4] + ["A part-time"], passage_snippets=ORCH_SNIPS)

# r23 Chinese prep-school handout
case("r23-chinese-type-labels.pdf",
     passage(ORCHARD) +
     [B("Questions 1-4 判断题"), P("判断下列陈述是否与原文一致，填写 TRUE、FALSE 或 NOT GIVEN。")] +
     numbered(TFNG_ITEMS[:4], 1, "{n}．{t}") + [GAP(),
      B("Questions 5-7 填空题"), P("从原文中选词填空，每空不超过两个单词（NO MORE THAN TWO WORDS）。"),
      Q("5．Sorel had once been employed as a ______ ."),
      Q("6．The trees were used to teach about ______ ."),
      Q("7．A part-time ______ was appointed.")] +
     key(["1-4 TRUE, NOT GIVEN, TRUE, FALSE", "5．surveyor", "6．pollination", "7．warden"], "参考答案"),
     [grp(1, 4, "true_false_not_given"), grp(5, 7, "sentence_completion")],
     {"1": "TRUE", "2": "NOT GIVEN", "3": "TRUE", "4": "FALSE", "5": "surveyor", "6": "pollination", "7": "warden"},
     TFNG_ITEMS[:4] + ["A part-time"], passage_snippets=ORCH_SNIPS)

# r24 第1-5题
case("r24-chinese-di-ti.pdf",
     passage(ORCHARD) +
     [B("第1-3题　单项选择"), P("Choose the correct letter，A，B，C or D．")] +
     sum([[Q(f"{i + 1}．{s}")] + [O(f"{l}．{o}") for l, o in zip("ABCD", opts)] for i, (s, opts, _) in enumerate(MCQ)], []) +
     [B("第4-7题　判断题"), P("TRUE / FALSE / NOT GIVEN")] +
     numbered(TFNG_ITEMS[:4], 4, "（{n}）{t}") +
     key(["1-3 BCA", "4 TRUE", "5 NOT GIVEN", "6 TRUE", "7 FALSE"], "参考答案"),
     [grp(1, 3, "single_choice", "ABCD"), grp(4, 7, "true_false_not_given")],
     {"1": "B", "2": "C", "3": "A", "4": "TRUE", "5": "NOT GIVEN", "6": "TRUE", "7": "FALSE"},
     [MCQ[0][0], MCQ[2][0]] + TFNG_ITEMS[:4], passage_snippets=ORCH_SNIPS)

# r25 watermark + repeated header/footer ad
case("r25-watermark-ads.pdf",
     passage(ORCHARD) + tfng_rubric(1, 6) + numbered(TFNG_ITEMS) + features_block(7) +
     key(["1 TRUE", "2 NOT GIVEN", "3 TRUE", "4 FALSE", "5 FALSE", "6 TRUE",
          "7 B", "8 A", "9 C", "10 A"]),
     [grp(1, 6, "true_false_not_given"), grp(7, 10, "matching_features", "ABCD")],
     {"1": "TRUE", "2": "NOT GIVEN", "3": "TRUE", "4": "FALSE", "5": "FALSE", "6": "TRUE",
      "7": "B", "8": "A", "9": "C", "10": "A"},
     TFNG_ITEMS + FEAT, passage_snippets=ORCH_SNIPS, watermark=True,
     forbidden=["IELTS Sprint Camp", "SAMPLE COPY"])

# r26 full 3-passage paper, 40 questions
FULL_P3 = ("The Quiet Craft of Indexing", [
    "A good index is rarely noticed. Readers turn to the back of a book, find the page they want and close the cover without a thought for the person who made the list.",
    "Indexers work under tight deadlines, usually after the pages have been set. They must decide which ideas a future reader is likely to look for, and which words that reader will use.",
    "Software can list every occurrence of a term, but it cannot tell a passing mention from a sustained discussion. For that reason publishers of serious non-fiction still hire people.",
    "The profession has its own quarrels. Some argue for long chains of page numbers, while others insist that any entry with more than six should be divided into subheadings.",
    "Electronic books were expected to make indexes obsolete. Instead, readers discovered that searching for a word returns far too many results to be useful.",
])
p1_items = TFNG_ITEMS
full = passage(ORCHARD)
full += tfng_rubric(1, 6) + numbered(p1_items)
full += [B("Questions 7–13"), P("Complete the notes below."),
         P("Choose ONE WORD AND/OR A NUMBER from the passage for each answer."), B("Orchard facts")]
notes = ["• first grafts requested in 7 ………", "• site: a disused 8 ……… line", "• over 9 ……… varieties grown",
         "• fee paid by a 10 ……… cooperative", "• fruit tested at 11 ……… sites", "• tasks listed in a monthly 12 ………",
         "• more than 13 ……… towns now visit"]
full += [Q(x) for x in notes]
full += [BR()] + passage(TIDES, labelled=True, number=2)
full += [B("Questions 14–19"), P("Reading Passage 2 has six paragraphs, A–F."),
         P("Which paragraph contains the following information?"),
         P("Write the correct letter, A–F, in boxes 14–19 on your answer sheet."),
         P("NB You may use any letter more than once.")]
info2 = ["a description of a mechanical device", "why early tables failed elsewhere", "the effect of bad weather",
         "a reason paper tables are still used", "the idea of combining waves", "who guarded early records"]
full += numbered(info2, 14)
full += [B("Questions 20–23"), P("Complete the summary below."), P("Choose ONE WORD ONLY from the passage for each answer."),
         P("A tide is the sum of regular 20 ……… . Each is driven by a motion of the Earth, moon or 21 ……… . A year of records at one 22 ……… is enough, and the result was once drawn by a machine using a single 23 ……… .")]
full += [B("Questions 24–26"), P("Complete the sentences below."), P("Choose NO MORE THAN TWO WORDS from the passage for each answer."),
         Q("24  Early tables linked water height to the age of the ……… ."),
         Q("25  Storms can raise the sea by more than a ……… ."),
         Q("26  Paper tables need no ……… .")]
full += [BR()] + passage(FULL_P3, number=3)
full += [B("Questions 27–31"), P("Choose the correct letter, A, B, C or D.")]
p3mcq = [("What does the writer say about readers?", ["They rarely think about the indexer.", "They dislike long indexes.", "They write their own lists.", "They ignore page numbers."], "A"),
         ("When do indexers usually work?", ["before the text is written", "after the pages are set", "during printing", "after publication"], "B"),
         ("Why do publishers still employ indexers?", ["Software is too costly.", "Authors demand it.", "Programs cannot judge importance.", "Laws require it."], "C"),
         ("What do indexers disagree about?", ["paper quality", "alphabetical order", "payment", "long strings of page numbers"], "D"),
         ("What happened with electronic books?", ["Indexes vanished.", "Searching proved insufficient.", "Sales fell.", "Indexers retired."], "B")]
for i, (s, opts, _) in enumerate(p3mcq):
    full.append(Q(f"{27 + i}  {s}"))
    full += [O(f"{l}  {o}") for l, o in zip("ABCD", opts)]
full += tfng_rubric(32, 36, 3, yn=True)
yn3 = ["Indexing receives too little recognition.", "Software will soon replace indexers.",
       "Indexers should be paid by the hour.", "Long chains of page numbers are unhelpful to readers.",
       "A word search can replace a good index."]
full += numbered(yn3, 32)
full += [B("Questions 37–40"), P("Look at the following statements and the list of groups below."),
         P("Match each statement with the correct group, A, B or C."), P("NB You may use any letter more than once.")]
feat3 = ["close the book without thinking of the maker", "must guess which words will be searched",
         "still pay for human work", "found that searching returns too much"]
full += numbered(feat3, 37) + [BOX(["List of Groups", "A  readers", "B  indexers", "C  publishers"])]
key3 = ["TRUE", "NOT GIVEN", "TRUE", "FALSE", "FALSE", "TRUE", "1994", "rail", "forty", "cider", "twelve", "calendar", "sixty",
        "D", "B", "E", "F", "C", "A", "waves", "sun", "harbour", "wire", "moon", "metre", "battery",
        "A", "B", "C", "D", "B", "YES", "NO", "NOT GIVEN", "NOT GIVEN", "NO", "A", "B", "C", "A"]
assert len(key3) == 40
full += key([f"{i + 1}  {a}" for i, a in enumerate(key3)])
case("r26-full-paper-40q.pdf", full,
     [grp(1, 6, "true_false_not_given"), grp(7, 13, "note_completion"),
      grp(14, 19, "matching_information", letters("F")), grp(20, 23, "summary_completion"),
      grp(24, 26, "sentence_completion"), grp(27, 31, "single_choice", "ABCD"),
      grp(32, 36, "yes_no_not_given"), grp(37, 40, "matching_features", "ABC")],
     {str(i + 1): a for i, a in enumerate(key3)},
     p1_items[:2] + info2[:2] + [p3mcq[4][0], yn3[4], feat3[3]],
     passage_snippets=ORCH_SNIPS + ["Harbour masters kept private tables", "A good index is rarely noticed"])

# r29 the same paper imported through the drawer's default "split into passages"
cases.append(dict(cases[-1], file="r29-full-paper-split.pdf", extra=dict(split=True)))

# r27 compact key "1-5 ABCDE"
case("r27-compact-key.pdf",
     passage(ORCHARD, labelled=True) +
     [B("Questions 1–5"), P("Reading Passage 1 has seven paragraphs, A–G."),
      P("Which paragraph contains the following information?"), P("Write the correct letter, A–G.")] +
     numbered(INFO) + key(["1-5 DAGCE"]),
     [grp(1, 5, "matching_information", letters("G"))],
     {"1": "D", "2": "A", "3": "G", "4": "C", "5": "E"}, INFO, passage_snippets=ORCH_SNIPS)

# r28 answer key set solid (one paragraph, no spacing between lines)
case("r28-tight-key.pdf",
     passage(ORCHARD) + tfng_rubric(1, 5) + numbered(TFNG_ITEMS[:5]) +
     [BR(), ("tight", ["Answer Key", "1 TRUE", "2 NOT GIVEN", "3 TRUE", "4 FALSE", "5 FALSE"])],
     [grp(1, 5, "true_false_not_given")],
     {"1": "TRUE", "2": "NOT GIVEN", "3": "TRUE", "4": "FALSE", "5": "FALSE"},
     TFNG_ITEMS[:5], passage_snippets=ORCH_SNIPS)

# --------------------------------------------------------------------------
# Listening
# --------------------------------------------------------------------------
def part(n, a, b):
    return [H(f"PART {n}   Questions {a}–{b}")]


FORM_ROWS = [["Name", "Teresa 1 ………"], ["Address", "14 2 ……… Road"], ["Bicycle colour", "3 ………"],
             ["Date lost", "last 4 ………"], ["Reward offered", "£ 5 ………"]]
case("l01-form.pdf",
     part(1, 1, 5) + [B("Questions 1–5"), P("Complete the form below."),
                      P("Write ONE WORD AND/OR A NUMBER for each answer."), B("LOST PROPERTY REPORT"),
                      TAB(FORM_ROWS)] + key(["1 Halloran", "2 Mill", "3 green", "4 Friday", "5 40"]),
     [grp(1, 5, "form_completion")], {"1": "Halloran", "2": "Mill", "3": "green", "4": "Friday", "5": "40"},
     ["LOST PROPERTY REPORT", "Bicycle colour", "Reward offered"], modality="listening")

case("l02-notes.pdf",
     part(4, 31, 36) + [B("Questions 31–36"), P("Complete the notes below."),
                        P("Write ONE WORD ONLY for each answer."), B("Urban beekeeping"),
                        P("Choosing a site"),
                        Q("• hives need morning 31 ………"), Q("• avoid strong 32 ………"), Q("• provide a shallow source of 33 ………"),
                        P("Through the year"),
                        Q("• inspect colonies every 34 ……… in summer"), Q("• feed with 35 ……… in autumn"),
                        Q("• protect the entrance from 36 ………")],
     [grp(31, 36, "note_completion")], {},
     ["Urban beekeeping", "hives need morning", "protect the entrance from"], modality="listening")

PLACES = ["café", "first aid post", "bird hide", "gift shop", "picnic area"]
case("l03-map.pdf",
     part(2, 11, 15) + [B("Questions 11–15"), P("Label the map below."),
                        P("Write the correct letter, A–H, next to Questions 11–15."),
                        MAP(letters("H"), "Wetland Visitor Park")] + numbered(PLACES, 11) +
     key(["11 C", "12 A", "13 H", "14 E", "15 B"]),
     [grp(11, 15, "plan_map_label_completion", letters("H"))],
     {"11": "C", "12": "A", "13": "H", "14": "E", "15": "B"}, PLACES, modality="listening")

COURSES = ["photography", "bread making", "Italian", "pottery", "first aid"]
COMMENTS = ["A  fully booked", "B  moved to a new room", "C  suitable for beginners only", "D  now cheaper",
            "E  taught online", "F  requires own equipment", "G  starts later than advertised"]
case("l04-matching.pdf",
     part(3, 21, 25) + [B("Questions 21–25"),
                        P("What does the organiser say about each of the following courses?"),
                        P("Choose FIVE answers from the box and write the correct letter, A–G, next to Questions 21–25."),
                        BOX(["Comments"] + COMMENTS), B("Courses")] + numbered(COURSES, 21) +
     key(["21 B", "22 D", "23 A", "24 F", "25 G"]),
     [grp(21, 25, "matching_features", letters("G"))],
     {"21": "B", "22": "D", "23": "A", "24": "F", "25": "G"}, COURSES + ["requires own equipment"], modality="listening")

case("l05-mcq-choose-two.pdf",
     part(3, 21, 24) + [B("Questions 21 and 22"), P("Choose TWO letters, A–E."),
                        P("Which TWO problems did the students have with their survey?")] +
     [O(f"{l}  {t}") for l, t in zip("ABCDE", ["too few replies", "unclear questions", "lost data", "high costs", "late approval"])] +
     [B("Questions 23–24"), P("Choose the correct letter, A, B or C."),
      Q("23  The tutor suggests that the students should"), O("A  repeat the survey."), O("B  interview local people."), O("C  change their topic."),
      Q("24  The presentation will be given"), O("A  in March."), O("B  in April."), O("C  in May.")] +
     key(["21/22 B, E (in either order)", "23 B", "24 C"]),
     [grp(21, 22, "multiple_choice", "ABCDE"), grp(23, 24, "single_choice", "ABC")],
     {"21&22": ["B", "E"], "23": "B", "24": "C"},
     ["Which TWO problems did the students have", "interview local people."], modality="listening")

case("l06-sentences-short.pdf",
     part(4, 31, 36) + [B("Questions 31–33"), P("Complete the sentences below."), P("Write NO MORE THAN TWO WORDS for each answer."),
                        Q("31  The first lighthouses burned ……… ."), Q("32  Rotating lenses were driven by ……… ."),
                        Q("33  Most lighthouses are now ……… ."),
                        B("Questions 34–36"), P("Answer the questions below."), P("Write NO MORE THAN THREE WORDS for each answer."),
                        Q("34  Who maintained the lamp at night?"), Q("35  What was painted on towers to identify them?"),
                        Q("36  Which museum holds the original lens?")],
     [grp(31, 33, "sentence_completion"), grp(34, 36, "short_answer")], {},
     ["The first lighthouses burned", "Which museum holds the original lens?"], modality="listening")

# --------------------------------------------------------------------------
# DOCX
# --------------------------------------------------------------------------
def AUTO(items, kind="num"): return ("auto", (kind, items))
def SOFT(lines): return ("soft", lines)
def ULINE(parts): return ("uline", parts)   # list of str or int (question number)


case("d01-auto-numbering.docx",
     passage(ORCHARD) + tfng_rubric(1, 4) + [AUTO(TFNG_ITEMS[:4])] +
     [B("Questions 5–7"), P("Choose the correct letter, A, B, C or D.")] +
     sum([[("autoq", s), AUTO(opts, "alpha")] for s, opts, _ in MCQ], []) +
     key(["1 TRUE", "2 NOT GIVEN", "3 TRUE", "4 FALSE", "5 B", "6 C", "7 A"]),
     [grp(1, 4, "true_false_not_given"), grp(5, 7, "single_choice", "ABCD")],
     {"1": "TRUE", "2": "NOT GIVEN", "3": "TRUE", "4": "FALSE", "5": "B", "6": "C", "7": "A"},
     TFNG_ITEMS[:4] + [MCQ[0][0], MCQ[0][1][1]], passage_snippets=ORCH_SNIPS)

ENT = ["Sorel’s request & the council’s reply date from 1994.", "Fewer than < 10 varieties survive today.",
       "“Windfall” means fruit blown from a tree.", "The warden’s calendar is revised every week."]
case("d02-entities-softbreaks.docx",
     passage(ORCHARD) + [SOFT(["Questions 1–4", "Do the following statements agree with the information given in Reading Passage 1?",
                               "Write TRUE, FALSE or NOT GIVEN."])] +
     [SOFT([f"{i + 1}  {t}" for i, t in enumerate(ENT)])] +
     key(["1 TRUE", "2 FALSE", "3 NOT GIVEN", "4 FALSE"]),
     [grp(1, 4, "true_false_not_given")], {"1": "TRUE", "2": "FALSE", "3": "NOT GIVEN", "4": "FALSE"},
     ENT, passage_snippets=ORCH_SNIPS)

case("d03-table.docx",
     passage(TIDES) + [B("Questions 1–4"), P("Complete the table below."), P("Choose ONE WORD ONLY from the passage for each answer."),
                       TAB([["Period", "Tool", "Weakness"],
                            ["before printing", "private 1 ………", "shared only within families"],
                            ["1600s", "printed lists", "wrong along the 2 ………"],
                            ["1872", "brass machine with a 3 ………", "slower than computers"],
                            ["today", "tables plus weather models", "disturbed by 4 ………"]])] +
     key(["1 tables", "2 coast", "3 wire", "4 wind"]),
     [grp(1, 4, "table_completion")], {"1": "tables", "2": "coast", "3": "wire", "4": "wind"},
     ["before printing", "shared only within families"], passage_snippets=["Harbour masters kept private tables"])

case("d04-underline-blanks.docx",
     passage(TIDES) + [B("Questions 1–3"), P("Complete the summary below."), P("Choose ONE WORD ONLY from the passage for each answer."),
                       ULINE(["The first tables linked water height to the age of the ", 1,
                              " . Scientists later treated a tide as a sum of ", 2,
                              " . Even now a severe ", 3, " can upset the forecast."])] +
     key(["1 moon", "2 waves", "3 storm"]),
     [grp(1, 3, "summary_completion")], {"1": "moon", "2": "waves", "3": "storm"},
     ["The first tables linked water height to the age of the", "can upset the forecast"],
     passage_snippets=["Harbour masters kept private tables"])

case("d05-listening-form.docx",
     part(1, 1, 5) + [B("Questions 1–5"), P("Complete the form below."), P("Write ONE WORD AND/OR A NUMBER for each answer."),
                      B("LOST PROPERTY REPORT"), TAB(FORM_ROWS)] + key(["1 Halloran", "2 Mill", "3 green", "4 Friday", "5 40"]),
     [grp(1, 5, "form_completion")], {"1": "Halloran", "2": "Mill", "3": "green", "4": "Friday", "5": "40"},
     ["LOST PROPERTY REPORT", "Bicycle colour"], modality="listening")


for source, target in (("r23-chinese-type-labels.pdf", "d06-chinese-type-labels.docx"),
                       ("r24-chinese-di-ti.pdf", "d07-chinese-di-ti.docx")):
    twin = next(c for c in cases if c["file"] == source)
    cases.append(dict(twin, file=target))


# --------------------------------------------------------------------------
# PDF renderer
# --------------------------------------------------------------------------
def style(text, **kw):
    cjk = any(ord(c) > 0x2E7F for c in text)
    base = dict(fontName="STSong-Light" if cjk else "Helvetica", fontSize=10.5, leading=15, spaceAfter=5)
    base.update(kw)
    if cjk:
        base["fontName"] = "STSong-Light"
        base["wordWrap"] = "CJK"
    return ParagraphStyle("s", **base)


def para(text, **kw):
    # Preserve runs of spaces (option labels such as "A  text").
    markup = escape(text).replace("    ", "&nbsp;&nbsp;&nbsp;&nbsp;").replace("  ", "&nbsp;&nbsp;")
    return Paragraph(markup, style(text, **kw))


class Drawing(Flowable):
    def __init__(self, height, painter):
        super().__init__()
        self.h, self.painter = height, painter

    def wrap(self, aw, ah):
        self.w = aw
        return aw, self.h

    def draw(self):
        self.painter(self.canv, self.w, self.h)


def flow_painter(steps):
    def paint(c, w, h):
        y = h - 30
        for i, text in enumerate(steps):
            c.rect(30, y, w - 60, 26)
            c.setFont("Helvetica", 10)
            c.drawCentredString(w / 2, y + 9, text)
            if i < len(steps) - 1:
                c.line(w / 2, y, w / 2, y - 18)
                c.line(w / 2 - 4, y - 12, w / 2, y - 18)
                c.line(w / 2 + 4, y - 12, w / 2, y - 18)
            y -= 44
    return paint


def diagram_painter(labels):
    def paint(c, w, h):
        cx = w / 2
        c.circle(cx - 60, 110, 22)
        c.circle(cx + 30, 110, 22)
        c.line(cx - 60, 132, cx + 30, 132)
        c.rect(cx + 90, 30, 60, 60)
        c.line(cx + 30, 88, cx + 90, 60)
        c.setFont("Helvetica", 10)
        for text, (x, y, tx, ty) in zip(labels, [(20, 160, cx - 70, 130), (cx - 30, 165, cx - 10, 133), (w - 90, 130, cx + 130, 90)]):
            c.drawString(x, y, text)
            c.line(x + 20, y - 3, tx, ty)
    return paint


def map_painter(letter_list, name):
    def paint(c, w, h):
        c.rect(20, 10, w - 40, h - 30)
        c.setFont("Helvetica-Bold", 11)
        c.drawCentredString(w / 2, h - 12, name)
        c.line(20, h / 2, w - 20, h / 2)
        c.line(w / 2, 10, w / 2, h - 20)
        c.setFont("Helvetica", 11)
        for i, l in enumerate(letter_list):
            x = 55 + (i % 4) * (w - 130) / 3
            y = h - 60 if i < 4 else 45
            c.rect(x, y, 30, 20)
            c.drawCentredString(x + 15, y + 6, l)
        c.drawString(w / 2 + 6, 16, "Entrance")
    return paint


def flowables(blocks, width):
    out = []
    for kind, val in blocks:
        if kind == "h":
            out.append(para(val, fontName="Helvetica-Bold", fontSize=13, leading=18, spaceBefore=4))
        elif kind == "b":
            out.append(para(val, fontName="Helvetica-Bold", spaceBefore=6))
        elif kind == "p":
            out.append(para(val))
        elif kind == "q":
            out.append(para(val, leading=17))
        elif kind == "o":
            out.append(para(val, leftIndent=22, spaceAfter=2))
        elif kind == "tight":
            out.append(Paragraph("<br/>".join(escape(x) for x in val), style("".join(val), leading=13)))
        elif kind == "box":
            t = Table([[[para(x, spaceAfter=1) for x in val]]], colWidths=[width * 0.85])
            t.setStyle(TableStyle([("BOX", (0, 0), (-1, -1), 0.8, colors.black)]))
            out += [t, Spacer(1, 8)]
        elif kind == "table":
            n = len(val[0])
            t = Table([[para(x, spaceAfter=1) for x in row] for row in val], colWidths=[width / n] * n)
            t.setStyle(TableStyle([("GRID", (0, 0), (-1, -1), 0.8, colors.black), ("VALIGN", (0, 0), (-1, -1), "TOP")]))
            out += [t, Spacer(1, 8)]
        elif kind == "flow":
            out.append(Drawing(44 * len(val) + 10, flow_painter(val)))
        elif kind == "diagram":
            out.append(Drawing(190, diagram_painter(val)))
        elif kind == "map":
            out.append(Drawing(230, map_painter(*val)))
        elif kind == "br":
            out.append(PageBreak())
        elif kind == "gap":
            out.append(Spacer(1, 12))
        elif kind == "cols2":
            pass
    return out


def render_pdf(spec, path):
    two = any(k == "cols2" for k, _ in spec["blocks"])
    watermark = spec["extra"].get("watermark")
    W, Hh = A4
    margin = 54

    def decorate(c, _doc):
        if not watermark:
            return
        c.saveState()
        c.setFillColor(colors.Color(0.82, 0.82, 0.82))
        c.setFont("Helvetica-Bold", 44)
        c.translate(W / 2, Hh / 2)
        c.rotate(45)
        c.drawCentredString(0, 0, "IELTS Sprint Camp SAMPLE COPY")
        c.restoreState()
        c.saveState()
        c.setFont("Helvetica", 8)
        c.drawString(margin, Hh - 26, "IELTS Sprint Camp - join our winter class today")
        c.drawString(margin, 24, "www.sprint-camp.example - scan to get free materials")
        c.drawRightString(W - margin, 24, f"Page {_doc.page}")
        c.restoreState()

    doc = BaseDocTemplate(str(path), pagesize=A4, title=path.stem)
    if two:
        cw = (W - 2 * margin - 20) / 2
        frames = [Frame(margin, margin, cw, Hh - 2 * margin, id="l"),
                  Frame(margin + cw + 20, margin, cw, Hh - 2 * margin, id="r")]
    else:
        cw = W - 2 * margin
        frames = [Frame(margin, margin, cw, Hh - 2 * margin, id="one")]
    doc.addPageTemplates([PageTemplate(id="p", frames=frames, onPage=decorate)])
    doc.build(flowables(spec["blocks"], cw - 12))


# --------------------------------------------------------------------------
# DOCX renderer
# --------------------------------------------------------------------------
def render_docx(spec, path):
    import docx
    from docx.enum.text import WD_BREAK
    from docx.oxml.ns import qn
    from docx.oxml import OxmlElement

    d = docx.Document()
    numbering = d.part.numbering_part.element

    def new_list(fmt, lvl_text):
        nid = 1 + max([int(n.get(qn("w:numId"))) for n in numbering.findall(qn("w:num"))] + [0])
        aid = 1 + max([int(n.get(qn("w:abstractNumId"))) for n in numbering.findall(qn("w:abstractNum"))] + [0])
        absn = OxmlElement("w:abstractNum")
        absn.set(qn("w:abstractNumId"), str(aid))
        lvl = OxmlElement("w:lvl")
        lvl.set(qn("w:ilvl"), "0")
        for tag, value in (("w:start", "1"), ("w:numFmt", fmt), ("w:lvlText", lvl_text)):
            e = OxmlElement(tag)
            e.set(qn("w:val"), value)
            lvl.append(e)
        absn.append(lvl)
        numbering.insert(0, absn)
        num = OxmlElement("w:num")
        num.set(qn("w:numId"), str(nid))
        ref = OxmlElement("w:abstractNumId")
        ref.set(qn("w:val"), str(aid))
        num.append(ref)
        numbering.append(num)
        return nid

    def listed(text, nid):
        p = d.add_paragraph(text)
        numPr = p._p.get_or_add_pPr().get_or_add_numPr()
        numPr.get_or_add_ilvl().val = 0
        numPr.get_or_add_numId().val = nid
        return p

    question_list = None
    for kind, val in spec["blocks"]:
        if kind == "h":
            d.add_heading(val, level=1)
        elif kind == "b":
            d.add_paragraph().add_run(val).bold = True
        elif kind == "tight":
            d.add_paragraph("\n".join(val))
        elif kind in ("p", "q", "o"):
            d.add_paragraph(val)
        elif kind in ("box", "table"):
            rows = [["\n".join(val)]] if kind == "box" else val
            t = d.add_table(rows=len(rows), cols=len(rows[0]))
            t.style = "Table Grid"
            for i, row in enumerate(rows):
                for j, text in enumerate(row):
                    t.cell(i, j).text = text
        elif kind == "br":
            d.add_paragraph().add_run().add_break(WD_BREAK.PAGE)
        elif kind == "auto":
            sub, items = val
            nid = new_list("upperLetter", "%1") if sub == "alpha" else new_list("decimal", "%1")
            for t in items:
                listed(t, nid)
        elif kind == "autoq":
            if question_list is None:
                question_list = new_list("decimal", "%1")
                start = numbering.findall(qn("w:abstractNum"))[0].find(qn("w:lvl")).find(qn("w:start"))
                start.set(qn("w:val"), "5")
            listed(val, question_list)
        elif kind == "soft":
            run = d.add_paragraph().add_run()
            for i, line in enumerate(val):
                if i:
                    run.add_break()
                run.add_text(line)
        elif kind == "uline":
            p = d.add_paragraph()
            for item in val:
                if isinstance(item, int):
                    p.add_run(f"{item} ")
                    p.add_run(" " * 16).underline = True
                else:
                    p.add_run(item)
    fixed = datetime.datetime(2026, 1, 1)
    d.core_properties.created = fixed
    d.core_properties.modified = fixed
    buf = io.BytesIO()
    d.save(buf)
    # Re-zip with fixed timestamps so the bytes are reproducible.
    with zipfile.ZipFile(buf) as src, zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as dst:
        for info in src.infolist():
            zi = zipfile.ZipInfo(info.filename, date_time=(2026, 1, 1, 0, 0, 0))
            zi.compress_type = zipfile.ZIP_DEFLATED
            dst.writestr(zi, src.read(info.filename))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    manifest = []
    for spec in cases:
        path = OUT / spec["file"]
        (render_docx if path.suffix == ".docx" else render_pdf)(spec, path)
        entry = {k: spec[k] for k in ("file", "modality", "groups", "answers", "snippets", "passageSnippets")}
        entry["forbidden"] = spec["extra"].get("forbidden", [])
        entry["keyLines"] = key_lines(spec["blocks"])
        entry["splitPassages"] = bool(spec["extra"].get("split"))
        manifest.append(entry)
    (OUT / "manifest.json").write_text(
        json.dumps({"version": 1, "cases": manifest}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"wrote {len(manifest)} cases to {OUT}")


if __name__ == "__main__":
    main()
