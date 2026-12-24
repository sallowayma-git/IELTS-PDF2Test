#!/usr/bin/env python3
"""Generate the independent HOLD-OUT recognition set.

Do not tune the recognition engine against individual cases in this set: it is
meant to measure generalisation. All text is original; layout and instruction
wording imitate real IELTS papers and prep-school handouts.

    python3 scripts/recognition/generate-rule-holdout.py            # write + verify
    python3 scripts/recognition/generate-rule-holdout.py --verify   # verify only

writes fixtures/rule-holdout/{*.pdf,*.docx,manifest.json}. Every expectation in
the manifest is produced by the same calls that lay out the documents.
Requires reportlab, python-docx, pypdfium2 and the Liberation, Carlito and
WenQuanYi Zen Hei fonts (output is byte-reproducible with the same versions).
"""
from __future__ import annotations

import datetime
import io
import json
import re
import sys
import zipfile
from pathlib import Path
from xml.sax.saxutils import escape

from reportlab import rl_config
from reportlab.lib import colors
from reportlab.lib.pagesizes import A4, letter as LETTER
from reportlab.lib.styles import ParagraphStyle
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.cidfonts import UnicodeCIDFont
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.platypus import (BaseDocTemplate, Flowable, Frame, NextPageTemplate,
                                PageBreak, PageTemplate, Paragraph, Spacer, Table,
                                TableStyle)

rl_config.invariant = 1

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "fixtures" / "rule-holdout"

FD = Path("/usr/share/fonts/truetype")
for _name, _file in {
    "Serif": "liberation/LiberationSerif-Regular.ttf", "Serif-B": "liberation/LiberationSerif-Bold.ttf",
    "Serif-I": "liberation/LiberationSerif-Italic.ttf",
    "Sans": "liberation/LiberationSans-Regular.ttf", "Sans-B": "liberation/LiberationSans-Bold.ttf",
    "Sans-I": "liberation/LiberationSans-Italic.ttf",
    "Calib": "crosextra/Carlito-Regular.ttf", "Calib-B": "crosextra/Carlito-Bold.ttf",
    "Calib-I": "crosextra/Carlito-Italic.ttf",
}.items():
    pdfmetrics.registerFont(TTFont(_name, str(FD / _file)))
pdfmetrics.registerFont(TTFont("Hei", str(FD / "wqy/wqy-zenhei.ttc"), subfontIndex=0))
pdfmetrics.registerFont(UnicodeCIDFont("STSong-Light"))

FONTS = {  # family -> (regular, bold, italic)
    "serif": ("Serif", "Serif-B", "Serif-I"),
    "sans": ("Sans", "Sans-B", "Sans-I"),
    "calibri": ("Calib", "Calib-B", "Calib-I"),
    "times": ("Times-Roman", "Times-Bold", "Times-Italic"),
    "helv": ("Helvetica", "Helvetica-Bold", "Helvetica-Oblique"),
}
ROMAN = "i ii iii iv v vi vii viii ix x xi xii".split()


def letters(last):
    return [chr(c) for c in range(65, ord(last) + 1)]


# ==========================================================================
# Original passages
# ==========================================================================
MARSH = ("Letting the Sea Back In", [
    "For three hundred years the farmers of the Orwen estuary treated the tide as an enemy. They raised banks of clay, dug straight ditches and turned grey mudflats into pasture that could carry sheep through the winter. The work was praised as a victory of order over waste.",
    "The banks, however, needed constant repair. After a storm surge in 1978 the county engineer calculated that maintaining one short section cost more each year than the entire value of the grazing behind it. His report was filed and largely forgotten.",
    "Twenty years later a different proposal appeared: instead of strengthening the wall, breach it. Sea water would return to the fields, silt would settle, and salt-tolerant plants would colonise the new ground. Many residents regarded the idea as surrender.",
    "The first breach was made in 2002. Within a single summer glasswort had appeared on the lower ground, and by the fifth year sea lavender and purslane covered much of the site. Young bass were recorded sheltering in the creeks, where none had been seen before.",
    "Not everything went to plan. The old ploughed soil was so compacted that water drained poorly, and large pools remained where ecologists had expected a network of winding channels. Later schemes loosen the ground with machinery before the sea is admitted.",
    "Economists found an unexpected benefit. A broad marsh absorbs the energy of waves, so the earth bank built further inland can be lower and cheaper than the one it replaces. Insurers have begun to take this into account when they set premiums for the village.",
    "Marshes also bury carbon, although how much is still disputed. Estimates from short cores vary by a factor of four, and researchers warn that buyers of carbon credits should treat confident figures with caution until longer records exist.",
    "Today visitors walk along the new bank and watch flocks of redshank feeding below. Some of the farmers who opposed the scheme now earn part of their income from guided walks, though they are quick to say that they still miss the fields.",
])
PENCIL = ("A Short History of the Pencil", [
    "The story usually begins in the sixteenth century, when a deposit of unusually pure graphite was found in the north of England. Shepherds used lumps of it to mark their sheep, and merchants soon realised that sticks cut from it could write on paper without ink.",
    "Because the material was soft and dirty to hold, early users wrapped it in string or sheepskin. Craftsmen in southern Germany later set slips of graphite into grooves cut in wooden rods, a method that survives in recognisable form today.",
    "Supplies of pure graphite were limited, and war cut France off from the English mines. In 1795 an engineer named Conté mixed powdered graphite with clay and fired the mixture in a kiln. By changing the proportion of clay he could make a lead that was harder or softer.",
    "American factories of the nineteenth century favoured red cedar, which smelled pleasant and did not splinter when sharpened. So much was cut that manufacturers eventually turned to incense cedar from the western mountains.",
    "The familiar yellow paint was a marketing decision. A company exhibiting in Paris in 1889 coated its finest pencils in yellow to suggest graphite from the East, and rivals copied the colour until buyers assumed that yellow meant quality.",
    "Predictions that the keyboard would finish the pencil have proved wrong. Carpenters, surveyors and examination candidates still rely on it, largely because it works upside down, survives freezing weather and can be erased.",
])
NOISE = ("Sleeping Through the City", [
    "Complaints about night noise are as old as cities themselves, but only recently have researchers been able to measure what noise does to a sleeping person. Small recorders worn on the wrist now show that sleepers can be disturbed without waking at all.",
    "Professor Dana Whitlock of the Harbour Institute followed two hundred volunteers for a month. Heart rate rose whenever a lorry passed, even among people who said in the morning that they had slept perfectly well.",
    "Her colleague Ravi Menon questioned whether such brief changes matter. In his view the important measure is how alert people feel the next day, and he found little difference between quiet and noisy streets on simple reaction tests.",
    "A third team, led by the physician Lucia Ferrante, looked at much longer periods. Using health records covering twelve years, they reported that residents beside busy roads were somewhat more likely to be treated for high blood pressure.",
    "City engineer Tomas Hale has concentrated on remedies. He argues that porous road surfaces cut tyre noise at source, whereas tall barriers merely move the problem to the upper floors of nearby buildings.",
    "The architect Mei Lin Osei prefers to change the home itself. Placing bedrooms at the rear and adding a second pane of glass, she says, costs less than rebuilding a road and can be done by one household without waiting for the council.",
])
OCTOPUS = ("Eight Arms and a Puzzle", [
    "An octopus in a laboratory tank will often learn to unscrew a jar with a crab inside it. After a few attempts the time needed falls sharply, and some animals remember the trick weeks later.",
    "Most of the animal's nerve cells are not in its head but in its arms. A severed arm will still recoil from a painful touch, which suggests that a good deal of control is delegated to the limbs.",
    "This arrangement puzzles scientists who assume that intelligence needs a single command centre. The octopus seems instead to issue general orders and leave the details of each sucker to local circuits.",
    "Unlike apes or crows, octopuses live short and mostly solitary lives. They cannot learn from their parents, who die before the young have grown, and so whatever each one knows it has discovered for itself.",
    "Keepers in public aquariums report that individuals differ in temperament. Some are shy and hide all day, while others squirt water at particular members of staff or pull apart the filters of their tanks.",
    "These reports are hard to test. A researcher who expects cleverness may read purpose into an accident, and the most careful studies now film the animals when no person is in the room.",
])
ICE = ("When Ice Was a Crop", [
    "Before mechanical refrigeration, ice was harvested from frozen ponds much as wheat is reaped from a field. Men with horse-drawn cutters scored the surface into squares and floated the blocks towards a sloping ramp.",
    "The blocks were stored in wooden houses with double walls, the gap between them packed with sawdust. Properly stacked, a winter's harvest could last through two summers.",
    "Ships carried the ice astonishing distances. A merchant from Boston sent cargoes to Calcutta, where a good part melted on the voyage but the remainder sold for a handsome price.",
    "Ice changed what people ate. Fish could travel inland, dairies could keep milk overnight, and brewers were able to make light beer in the warmest months.",
    "The trade declined when factories learned to freeze clean water on demand. Pond ice was increasingly contaminated by sewage, and a series of typhoid scares persuaded customers to switch.",
    "Little physical evidence remains. A few brick pits survive on country estates, and an occasional iron saw turns up in a barn, often mistaken for a tool used in forestry.",
])
MAPS = ("The Stubborn Paper Map", [
    "Sales of folding road maps collapsed when navigation arrived on telephones, and several long-established publishers closed. The obituaries, however, were premature.",
    "Walking clubs reported that members who relied on a screen often reached their destination without any idea of the country they had crossed. A sheet spread on a table shows the whole valley at once, and the eye picks out relationships that a small window hides.",
    "Emergency services keep printed atlases in their vehicles. Batteries fail, signals vanish in narrow gorges, and a mistaken turn at night can cost many minutes.",
    "Schools have rediscovered the map as well. Teachers say that pupils who plot a route with a ruler and a piece of thread understand scale far better than those who simply watch a moving arrow.",
    "Publishers that survived did so by printing on tear-resistant stock and by letting customers choose the centre of their own sheet, a service that now accounts for a fifth of orders at one firm.",
])
ROOF = ("Painting the Town White", [
    "A dark roof in summer can grow hot enough to soften its own covering. Much of that heat passes into the rooms below, and the remainder warms the air of the street.",
    "Coating roofs with a reflective white layer is perhaps the cheapest remedy available. Trials in a warehouse district lowered indoor temperatures on the top floor by several degrees.",
    "The effect is weaker than early enthusiasts hoped. Dust and soot dull the surface within two or three years, so owners must wash or repaint it if the saving is to continue.",
    "In cold regions there is a penalty, because a pale roof gathers less warmth in winter. Modellers nevertheless conclude that most temperate cities gain more than they lose.",
    "Some councils now require light colours on new flat roofs, while others offer a small grant. Uptake has been greatest where the grant is paid before the work begins.",
])
BREAD = ("The Slow Return of Sourdough", [
    "A sourdough starter is nothing more than flour and water left long enough to be colonised by wild yeasts and bacteria. Bakers feed it daily and discard part of it to keep the mixture lively.",
    "The bacteria produce acids that give the loaf its sharp taste and also slow the growth of mould. A well-made loaf can therefore stay fresh for most of a week.",
    "Industrial bakeries abandoned the method because it was slow and hard to predict. Packets of commercial yeast raise dough in an hour, and every batch behaves alike.",
    "Interest revived among home bakers, who exchanged starters with neighbours and gave them names. Claims that sourdough cures digestive complaints run far ahead of the evidence.",
])

# ==========================================================================
# Case model: every builder lays out blocks AND records the expectation
# ==========================================================================
CASES: list["Case"] = []


class Alt:
    """A key entry whose printed form differs from the accepted values."""

    def __init__(self, shown, *values):
        self.shown, self.values = shown, list(values)


class Case:
    def __init__(self, file, modality="reading", messy=False, split=False, **theme):
        self.file, self.modality, self.messy, self.split = file, modality, messy, split
        self.theme = dict(font="serif", size=11, lead=1.3, margin=64, page=A4, space=5)
        self.theme.update(theme)
        self.blocks, self.groups, self.answers = [], [], {}
        self.snippets, self.passage_snippets, self.forbidden, self.key_lines = [], [], [], []
        CASES.append(self)

    # -- blocks ------------------------------------------------------------
    def add(self, kind, *val):
        self.blocks.append((kind, val))
        return self

    def h(self, t, **kw): return self.add("h", t, kw)
    def p(self, t, **kw): return self.add("p", t, kw)
    def b(self, t, **kw): return self.add("b", t, kw)
    def i(self, t, **kw): return self.add("i", t, kw)
    def br(self): return self.add("br")
    def gap(self, h=10): return self.add("gap", h)
    def cols(self, n): return self.add("cols", n)
    def box(self, lines, width=0.9, bold_first=True): return self.add("box", lines, width, bold_first)
    def table(self, rows, widths=None, grid=True): return self.add("table", rows, widths, grid)

    # -- expectations ------------------------------------------------------
    def group(self, start, end, task, options=None):
        g = {"start": start, "end": end, "taskType": task}
        if options:
            g["optionLabels"] = list(options)
        self.groups.append(g)

    def snip(self, *texts):
        self.snippets += list(texts)

    def ans(self, number, value):
        """number: int or 'a&b' for an unordered set."""
        self.answers[str(number)] = value

    def passage(self, which, title_lines=(), label=None, first_snips=(1, -1)):
        title, paras = which
        for line in title_lines:
            self.p(line)
        self.h(title, align=1)
        for i, text in enumerate(paras):
            if label:
                self.add("para", label.format(chr(65 + i)), text)
            else:
                self.p(text, justify=True)
        for idx in first_snips:
            # A mid-paragraph run of words, so that labels cannot interfere.
            words = paras[idx].split()
            self.passage_snippets.append(" ".join(words[2:9]))
        return self

    def q(self, n, text, style="{n}", indent=28, snip=True):
        self.add("q", style.format(n=n), text, indent)
        if snip:
            self.snippets.append(re.split(r"\s*(?:\.{4,}|…|_{3,}|\(\d+\)|\[\d+\])", text)[0].strip() or text)
        return self

    def opts(self, pairs, style="{l}", indent=28, per_line=1, snip=()):
        self.add("opts", [(style.format(l=l), t) for l, t in pairs], indent, per_line)
        for i in snip:
            self.snippets.append(pairs[i][1])
        return self

    # -- answer key ----------------------------------------------------------
    def shown(self, key):
        v = self.answers[key]
        if isinstance(v, Alt):
            return v.shown
        return ", ".join(v) if isinstance(v, list) else v

    def key_line_list(self, lines):
        self.key_lines += lines
        for line in lines:
            self.add("keyline", line)
        return self

    def key(self, title, fmt="{n} {a}", per_line=1, keys=None, sep="      ", newpage=True):
        if newpage:
            self.br()
        if title:
            self.h(title)
        keys = keys or list(self.answers)
        items = [fmt.format(n=k.replace("&", " & "), a=self.shown(k)) for k in keys]
        return self.key_line_list([sep.join(items[i:i + per_line]) for i in range(0, len(items), per_line)])

    def key_table(self, keys, cols, head=("", "")):
        """Multi-column answer table, numbered down each column."""
        rows_n = -(-len(keys) // cols)
        rows = [[h for _ in range(cols) for h in head]] if head[0] else []
        for r in range(rows_n):
            row = []
            for c in range(cols):
                i = c * rows_n + r
                if i < len(keys):
                    row += [keys[i].replace("&", " & "), self.shown(keys[i])]
                    self.key_lines.append(f"{row[-2]} {row[-1]}")
                else:
                    row += ["", ""]
            rows.append(row)
        return self.table(rows, [0.4, 1.3] * cols)

    def value(self, v):
        return v.values if isinstance(v, Alt) else v

    def manifest(self):
        return {"file": self.file, "modality": self.modality, "groups": self.groups,
                "answers": {k: self.value(v) for k, v in self.answers.items()},
                "snippets": self.snippets, "passageSnippets": self.passage_snippets,
                "forbidden": self.forbidden, "keyLines": self.key_lines, "splitPassages": self.split}


# -- reusable question blocks ------------------------------------------------
def tf_items(c, first, items, style="{n}", indent=28):
    for i, (text, answer) in enumerate(items):
        c.q(first + i, text, style, indent)
        c.ans(first + i, answer)


def mcq_items(c, first, items, qstyle="{n}", ostyle="{l}", per_line=1, indent=28, snip_opts=(1,)):
    for i, (stem, options, answer) in enumerate(items):
        c.q(first + i, stem, qstyle)
        labels = letters(chr(64 + len(options)))
        c.opts(list(zip(labels, options)), ostyle, indent + 16, per_line,
               snip=[k if k >= 0 else len(options) + k for k in snip_opts])
        c.ans(first + i, answer)


# ==========================================================================
# PDF cases
# ==========================================================================
# 01 -- TFNG with T/F/NG key
c = Case("h01-tfng-abbrev-key.pdf", font="serif", size=12, lead=1.25, margin=72)
c.p("Reading Passage 1", align=1)
c.i("Spend about 20 minutes on this section. It has 13 questions in the full test; only the first set is printed here.")
c.passage(PENCIL)
c.br()
c.b("Questions 1 – 7")
c.p("Do the following statements agree with the information given in the text?")
c.p("Next to each number 1–7, write")
c.table([["TRUE", "if the statement agrees with the information"],
         ["FALSE", "if the statement contradicts the information"],
         ["NOT GIVEN", "if there is no information on this"]], [1, 4], grid=False)
tf_items(c, 1, [
    ("Graphite was first put to use by people who wanted a new way of marking livestock.", "TRUE"),
    ("German craftsmen held their graphite in grooves made in pieces of wood.", "TRUE"),
    ("Conté worked for the owners of the English mines before moving to France.", "NOT GIVEN"),
    ("Adding clay in different amounts had no effect on how hard a lead was.", "FALSE"),
    ("Red cedar was chosen partly because it could be sharpened cleanly.", "TRUE"),
    ("Yellow paint was first used in order to hide poor-quality wood.", "FALSE"),
    ("Pencil sales have risen every year since computers became common.", "NOT GIVEN"),
], "{n}.")
short = {"TRUE": "T", "FALSE": "F", "NOT GIVEN": "NG"}
c.br().h("Answers")
c.key_line_list([f"{k}. {short[v]}" for k, v in c.answers.items()])
c.group(1, 7, "true_false_not_given")

# 02 -- YNNG, questions BEFORE the passage, multi-answer key lines
c = Case("h02-ynng-questions-first.pdf", font="calibri", size=11.5, lead=1.35, margin=56)
c.b("Questions 14–19")
c.p("Do the following statements reflect the views of the writer in Reading Passage 2?")
c.p("In boxes 14–19 on your answer sheet, write:")
c.table([["YES", "if the statement reflects the views of the writer"],
         ["NO", "if the statement contradicts the views of the writer"],
         ["NOT GIVEN", "if it is impossible to say what the writer thinks about this"]], [1, 4.5], grid=False)
tf_items(c, 14, [
    ("Those who announced the end of the printed map spoke too soon.", "YES"),
    ("A small screen is as good as a large sheet for showing how places relate to one another.", "NO"),
    ("Emergency crews ought to stop carrying atlases once signal coverage improves.", "NOT GIVEN"),
    ("Letting buyers choose the centre of their own sheet has helped some publishers to stay in business.", "YES"),
    ("Custom-centred sheets are too expensive for most walkers.", "NOT GIVEN"),
    ("Walkers who follow a screen may learn little about the landscape.", "YES"),
])
c.br()
c.p("READING PASSAGE 2", align=1)
c.i("You should spend about 20 minutes on Questions 14–19, which are based on Reading Passage 2 below.")
c.passage(MAPS)
short = {"YES": "Y", "NO": "N", "NOT GIVEN": "NG"}
c.br().h("KEY")
c.key_line_list(["    ".join(f"{k} {short[c.answers[k]]}" for k in row)
                 for row in (["14", "15", "16"], ["17", "18", "19"])])
c.group(14, 19, "yes_no_not_given")

# 03 -- five-option MCQ, long stems, hanging wrapped options
MCQ5 = [
    ("According to the first paragraph, what have wrist recorders made it possible for researchers to discover about people who live in noisy parts of a city?",
     ["that they generally go to bed later than people who live in quieter districts, whatever their age or occupation",
      "that their sleep may be interrupted even though they remain unaware of it and never actually wake up",
      "that they complain about noise far more often now than residents of the same streets did in earlier centuries",
      "that they need a longer period of rest in order to feel as alert as other people do on the following day",
      "that lorries disturb them less than any other kind of vehicle that passes the window during the night"], "B"),
    ("What point does the writer make about the findings of the study which made use of health records collected over a period of twelve years?",
     ["They proved beyond reasonable doubt that traffic noise is the main cause of high blood pressure in adults.",
      "They contradicted the measurements of heart rate which had been taken from volunteers wearing recorders.",
      "They indicated a modest association between living next to a busy road and receiving a certain treatment.",
      "They showed that people who move away from main roads recover their health within a very short time.",
      "They could not be used because too many of the residents had changed address while the study was running."], "C"),
    ("Why does the city engineer mentioned in the passage have doubts about building tall barriers along the sides of major roads?",
     ["They are more expensive to construct than any new kind of road surface that is currently available.",
      "They make the street look unattractive and are therefore opposed by most of the people who live there.",
      "They need frequent cleaning and repair if they are to carry on working in the way that was intended.",
      "They reduce tyre noise in summer but have very little effect during the colder months of the year.",
      "They may simply redirect the sound so that it reaches people living higher up in the neighbouring blocks."], "E"),
]
c = Case("h03-mcq-five-options-long.pdf", font="calibri", size=12, lead=1.2, margin=68)
c.passage(NOISE)
c.br()
c.b("Questions 27-29")
c.i("Choose the correct letter, A, B, C, D or E.")
c.i("Write your answers in boxes 27-29 on your answer sheet.")
mcq_items(c, 27, MCQ5, snip_opts=(1, -1))
c.key("Answers", "Question {n}: {a}")
c.group(27, 29, "single_choice", letters("E"))

# 04 -- choose THREE (7 options) and choose TWO, "IN EITHER ORDER"
c = Case("h04-choose-three-and-two.pdf", font="helv", size=10.5, lead=1.45, margin=60)
c.passage(MARSH)
c.br()
c.b("Questions 8, 9 and 10")
c.p("Which THREE of the following outcomes of the first breach, or of schemes like it, are mentioned by the writer?")
c.p("Choose THREE letters, A–G, and write them in boxes 8, 9 and 10 on your answer sheet.")
three = ["New kinds of salt-tolerant plant became established.", "The village was abandoned by most of its residents.",
         "Fish began to use the creeks for shelter.", "Sheep grazing increased on the higher ground.",
         "The inland bank could be built to a more modest height.", "Carbon credits were sold to an airline.",
         "A new harbour was opened for fishing boats."]
c.opts(list(zip(letters("G"), three)), indent=24, snip=(0, 6))
c.gap(14)
c.b("Questions 11 and 12")
c.p("Choose TWO letters, A–E.")
c.p("Which TWO problems or uncertainties does the writer describe?")
two = ["a shortage of clay for the new bank", "poor drainage caused by hardened soil",
       "the loss of redshank from the estuary", "widely differing estimates of stored carbon",
       "a refusal by insurers to cover the village"]
c.opts(list(zip(letters("E"), two)), indent=24, snip=(1, 3))
c.snip("Which THREE of the following outcomes", "Which TWO problems or uncertainties")
c.ans("8&9&10", ["A", "C", "E"])
c.ans("11&12", ["B", "D"])
c.br().h("Answer key")
c.key_line_list(["8, 9, 10   A, C, E  (IN ANY ORDER)", "11 & 12   B, D  (IN EITHER ORDER)"])
c.group(8, 10, "multiple_choice", letters("G"))
c.group(11, 12, "multiple_choice", letters("E"))

# 05 -- headings i..xii with an example, questions before the passage
HEADS12 = ["A summer of rapid change", "Reclaiming land from the water", "Disagreement over a hidden store",
           "An old sum that did not add up", "Lessons learned from standing water", "A radical suggestion",
           "Changed lives and mixed feelings", "A natural shield that saves money", "The decline of sheep farming",
           "How the tide is measured", "Birds that failed to return", "A law that protected the banks"]
c = Case("h05-headings-xii-example.pdf", font="times", size=11.5, lead=1.3, margin=70)
c.b("Questions 27–33")
c.p("Reading Passage 3 has eight paragraphs, A–H.")
c.p("Choose the correct heading for paragraphs B–H from the list of headings below.")
c.p("Write the correct number, i–xii, in boxes 27–33 on your answer sheet.")
c.box(["List of Headings"] + [f"{r}    {t}" for r, t in zip(ROMAN, HEADS12)], 0.8)
c.snip(HEADS12[0], HEADS12[9], HEADS12[11])
c.i("Example                                   Answer")
c.p("Paragraph A                               ii")
c.gap()
for n, (letter_, ans) in enumerate(zip("BCDEFGH", ["iv", "vi", "i", "v", "viii", "iii", "vii"]), 27):
    c.q(n, f"Paragraph {letter_}", "{n}", snip=False)
    c.ans(n, ans)
c.br()
c.p("Reading Passage 3", align=1)
c.passage(MARSH, label="{}")
c.key("ANSWERS", "{n}  {a}", newpage=True)
c.group(27, 33, "matching_headings", ROMAN[:12])

# 06 -- headings with dotted numerals, no box, after passage; messy footer
c = Case("h06-headings-dotted-footer.pdf", messy=True, font="sans", size=10, lead=1.5, margin=58,
         page=LETTER, footer="Bright Path Test Prep · unit 7 · do not photocopy", pagenum="- {p} -")
c.passage(OCTOPUS, label="Paragraph {}")
c.br()
c.b("QUESTIONS 1-6")
c.p("The reading passage has six paragraphs, A-F. Choose the most suitable heading for each paragraph from the list below. Write the appropriate numbers (i-ix) in boxes 1-6. There are more headings than paragraphs so you will not use them all.")
c.b("List of headings")
heads = ["Thinking with the limbs", "A problem of interpretation", "Learning to open containers",
         "A challenge to a common assumption", "Knowledge gained without teachers", "Distinct personalities",
         "Why octopuses change colour", "The risks of keeping wild animals", "A diet of shellfish"]
for r, t in zip(ROMAN, heads):
    c.add("q", f"{r}.", t, 34)
c.snip(heads[0], heads[6], heads[8])
c.gap(12)
for n, (letter_, ans) in enumerate(zip("ABCDEF", ["iii", "i", "iv", "v", "vi", "ii"]), 1):
    c.q(n, f"Paragraph {letter_} ____________", "{n}.", snip=False)
    c.ans(n, ans)
c.key("Answers", "{n}. {a}", per_line=3)
c.forbidden += ["Bright Path Test Prep", "do not photocopy"]
c.group(1, 6, "matching_headings", ROMAN[:9])

# 07 -- matching information, bracketed paragraph letters, 参考答案 compact line
c = Case("h07-matching-info-compact.pdf", messy=True, font="times", size=11, lead=1.2, margin=54)
c.passage(ICE, label="[{}]")
c.gap(14)
c.b("Questions 5-9")
c.p("The text has six sections, A-F. Which section mentions the following? Write the correct letter A-F on lines 5-9. N.B. You may use any letter more than once.")
for n, (text, a) in enumerate([
        ("a health concern that turned buyers away from a natural product", "E"),
        ("the insulating material used inside storage buildings", "B"),
        ("an object whose original purpose people often fail to recognise", "F"),
        ("a distant market where a cargo was profitable despite losses", "C"),
        ("a drink that could be produced out of season", "D")], 5):
    c.q(n, f"{text}  ______", "{n})")
    c.ans(n, a)
c.br().h("参考答案")
c.key_line_list(["5-9  " + " ".join(c.answers.values())])
c.group(5, 9, "matching_information", letters("F"))

# 08 -- matching features with a five-person list in a table
FEATURES = [
    ("found that people's bodies reacted to traffic although they reported an undisturbed night", "A"),
    ("doubted that short-lived physical responses are of much practical importance", "B"),
    ("linked long-term exposure to a greater likelihood of needing medical treatment", "C"),
    ("recommends a type of road surface in preference to walls beside the road", "D"),
    ("suggests an improvement that individual residents can carry out for themselves", "E"),
    ("used tests of response speed to compare different neighbourhoods", "B"),
]
c = Case("h08-matching-features-table.pdf", font="calibri", size=11, lead=1.4, margin=62)
c.passage(NOISE)
c.br()
c.b("Questions 21 – 26")
c.p("Look at the following findings and suggestions (Questions 21–26) and the list of people below.")
c.p("Match each finding or suggestion with the correct person, A–E.")
c.p("Write the correct letter, A–E, in boxes 21–26 on your answer sheet.")
c.p("NB  You may use any letter more than once.")
people = ["Dana Whitlock", "Ravi Menon", "Lucia Ferrante", "Tomas Hale", "Mei Lin Osei"]
for n, (text, a) in enumerate(FEATURES, 21):
    c.q(n, text)
    c.ans(n, a)
c.gap()
c.b("List of People", align=1)
c.table([[l, p] for l, p in zip("ABCDE", people)], [0.6, 3])
c.snip(*people[:2], people[4])
c.key("Answer Key", "{n}\u2003{a}", per_line=2)
c.group(21, 26, "matching_features", letters("E"))

# 09 -- sentence endings A-H, questions set in two columns
c = Case("h09-endings-two-column.pdf", messy=True, font="serif", size=10, lead=1.2, margin=44,
         header="Academic Reading Practice Test 4")
c.passage(PENCIL)
c.cols(2)
c.b("Questions 1-5")
c.p("Complete each sentence with the correct ending, A-H, below.")
c.p("Write the correct letter, A-H, in boxes 1-5 on your answer sheet.")
stems = [("Shepherds in northern England", "D"), ("The shortage that France experienced", "A"),
         ("The method developed by Conté", "F"), ("The heavy demand for red cedar", "B"),
         ("The decision to paint pencils yellow", "H")]
ends = ["led an engineer to look for a substitute recipe.", "forced makers to find another kind of tree.",
        "was first announced by a German newspaper.", "made use of the mineral for a practical farm task.",
        "caused the English mines to be closed for ever.", "allowed the hardness of a lead to be controlled.",
        "made pencils much cheaper to manufacture.", "was intended to suggest an eastern origin."]
for n, (s, a) in enumerate(stems, 1):
    c.q(n, s, "{n}", 20)
    c.ans(n, a)
c.gap()
for l, t in zip("ABCDEFGH", ends):
    c.add("q", l, t, 20)
c.snip(ends[0], ends[2], ends[6])
c.add("colbreak")
c.b("Questions 6-8")
c.p("Choose the correct letter, A, B or C.")
mcq_items(c, 6, [
    ("What did early users wrap round graphite?", ["paper or cloth", "string or sheepskin", "leather or wire"], "B"),
    ("Where did the company show its yellow pencils?", ["in Paris", "in London", "in Boston"], "A"),
    ("Why is the pencil still useful to some workers?", ["It never needs sharpening.", "It leaves a permanent mark.",
                                                        "It functions in freezing conditions."], "C"),
], "{n}", "{l}", indent=4, snip_opts=(2,))
c.cols(1)
c.key("答案", "{n}-{a}", per_line=4, newpage=False)
c.group(1, 5, "matching_sentence_endings", letters("H"))
c.group(6, 8, "single_choice", letters("C"))

# 10 -- short answer + sentence completion, alternative answers
c = Case("h10-short-answer-alternatives.pdf", font="sans", size=11, lead=1.35, margin=66)
c.passage(ROOF)
c.br()
c.b("Questions 1-4")
c.p("Answer the questions below using NO MORE THAN THREE WORDS from the passage for each answer.")
c.p("Write your answers on lines 1-4.")
for n, (text, a) in enumerate([
        ("What can happen to the covering of a dark roof in hot weather?", "soften"),
        ("In what kind of district were the trials carried out?", Alt("(a) warehouse (district)", "warehouse", "a warehouse", "warehouse district", "a warehouse district")),
        ("Apart from dust, what dulls a white surface?", "soot"),
        ("What do some councils offer to encourage owners?", Alt("(a) (small) grant", "grant", "a grant", "small grant", "a small grant"))], 1):
    c.q(n, text, "{n}")
    c.p("………………………………………………………")
    c.ans(n, a)
c.gap()
c.b("Questions 5-8")
c.p("Complete the sentences below. Use ONE WORD ONLY from the passage for each gap.")
for n, (text, a) in enumerate([
        ("Reflective paint may be the .................... solution to overheated roofs.", "cheapest"),
        ("Owners need to wash or .................... the roof to keep the benefit.", "repaint"),
        ("In winter a pale roof collects less .................... than a dark one.", "warmth"),
        ("The favoured .................... for new flat roofs are light ones.", Alt("colours / colors", "colours", "colors"))], 5):
    c.q(n, text)
    c.ans(n, a)
c.key("Answer Key")
c.group(1, 4, "short_answer")
c.group(5, 8, "sentence_completion")

# 11 -- summary with a boxed two-column word bank A-J
c = Case("h11-summary-word-bank.pdf", font="times", size=12, lead=1.4, margin=76)
c.passage(ICE)
c.br()
c.b("Questions 36–40")
c.p("Complete the summary using the list of words and phrases, A–J, below.")
c.i("Write the correct letter, A–J, in boxes 36–40 on your answer sheet.")
c.b("The natural ice trade", align=1)
c.p("Blocks were cut from ponds and kept in buildings whose hollow walls were filled with 36 ............ . Some cargoes were shipped as far as India, where the ice that had not 37 ............ could still be sold profitably. Among those who benefited were 38 ............ , who could now work through the hottest season. Business fell away partly because of fears about 39 ............ , and today the old saws are sometimes taken for 40 ............ equipment.", justify=True)
c.gap()
bank = ["farming", "sawdust", "brewers", "disease", "melted", "sailors", "forestry", "straw", "expense", "broken"]
rows = [[f"{l}  {w}" for l, w in zip("ABCDE", bank[:5])], [f"{l}  {w}" for l, w in zip("FGHIJ", bank[5:])]]
c.table([list(r) for r in zip(*rows)], [1, 1])
c.snip("The natural ice trade", "Blocks were cut from ponds", "forestry", "brewers")
for n, a in zip(range(36, 41), "BECDG"):
    c.ans(n, a)
c.key("Answers", per_line=5)
c.group(36, 40, "summary_completion", letters("J"))

# 12 -- table completion with several blanks per row
c = Case("h12-table-multi-blank.pdf", messy=True, font="calibri", size=9.5, lead=1.25, margin=40,
         header="Handout 12  |  Name: ______________   Date: ________")
c.passage(BREAD)
c.gap(12)
c.b("Questions 1–8")
c.p("Complete the table below. Write ONE WORD ONLY from the passage in each space.")
c.b("Two ways of raising bread", align=1)
c.table([["", "Sourdough", "Commercial yeast"],
         ["Source of yeast", "flour and water colonised by 1 ______ yeasts and 2 ______", "bought in 3 ______"],
         ["Speed", "4 ______ and difficult to 5 ______", "dough rises in an 6 ______"],
         ["Result", "a 7 ______ taste; resists 8 ______", "every batch behaves alike"]], [1, 2.2, 1.6])
c.snip("Two ways of raising bread", "Source of yeast", "dough rises in an", "flour and water colonised by")
for n, a in enumerate(["wild", "bacteria", "packets", "slow", "predict", "hour", "sharp", Alt("mould / mold", "mould", "mold")], 1):
    c.ans(n, a)
c.key("KEY", "{n}) {a}", per_line=2)
c.group(1, 8, "table_completion")

# 13 -- notes with sub-headings and two bullet levels
c = Case("h13-notes-nested-bullets.pdf", font="calibri", size=12, lead=1.3, margin=72)
c.passage(MARSH)
c.br()
c.b("Questions 1–7")
c.p("Complete the notes below.")
c.p("Choose ONE WORD AND/OR A NUMBER from the passage for each answer.")
c.p("Write your answers in boxes 1–7 on your answer sheet.")
c.box(["The Orwen estuary scheme"], 1.0)
c.b("Old approach")
c.add("q", "•", "land protected by banks made of 1 ………………", 16)
c.add("q", "•", "grazing land supported 2 ……………… in the cold season", 16)
c.b("Change of plan")
c.add("q", "•", "first opening in the wall: 3 ………………", 16)
c.add("q", "•", "early results:", 16)
c.add("sub", "–", "plant called 4 ……………… appeared in the first summer")
c.add("sub", "–", "young 5 ……………… found in the creeks")
c.b("Difficulties and benefits")
c.add("q", "•", "ground must now be loosened using 6 ……………… beforehand", 16)
c.add("q", "•", "wider marsh reduces the force of 7 ………………", 16)
c.snip("The Orwen estuary scheme", "Old approach", "land protected by banks made of", "plant called",
       "Difficulties and benefits")
for n, a in enumerate(["clay", "sheep", "2002", "glasswort", "bass", "machinery", "waves"], 1):
    c.ans(n, a)
c.key("Answers", "{n}\u2002{a}")
c.group(1, 7, "note_completion")

# 14 -- flow chart with multi-line boxes, then a labelled diagram
c = Case("h14-flowchart-and-diagram.pdf", font="sans", size=10.5, lead=1.35, margin=60)
c.passage(ICE)
c.br()
c.b("Questions 9-12")
c.p("Complete the flow chart below. Write NO MORE THAN TWO WORDS for each answer.")
c.b("From pond to customer", align=1)
c.add("flow", [["The surface of the frozen pond is marked into", "9 ................ with a horse-drawn tool."],
               ["Blocks are floated along the water towards a", "10 ................ ."],
               ["Ice is stacked in a house with", "11 ................ walls."],
               ["Among its users, milk can now be kept cold","overnight by 12 ................ ."]])
c.snip("From pond to customer", "The surface of the frozen pond", "Blocks are floated along")
for n, a in zip(range(9, 13), ["squares", Alt("(sloping) ramp", "ramp", "sloping ramp"), "double", "dairies"]):
    c.ans(n, a)
c.br()
c.b("Questions 13-15")
c.p("Label the diagram below. Choose ONE WORD ONLY from the passage for each answer.")
c.b("Cross-section of an ice house", align=1)
c.add("icehouse", ["13 ..........", "14 ..........", "15 .........."])
c.snip("Cross-section of an ice house")
for n, a in zip(range(13, 16), ["ramp", "sawdust", "blocks"]):
    c.ans(n, a)
c.key("Answer key")
c.group(9, 12, "flowchart_completion")
c.group(13, 15, "diagram_label_completion")

# 15 -- listening map labelling, letters A-I inside the picture
c = Case("h15-listening-map.pdf", "listening", font="calibri", size=12, lead=1.3, margin=60)
c.h("SECTION 2     Questions 11–17", align=0)
c.b("Questions 11–17")
c.p("Label the plan below.")
c.p("Write the correct letter, A–I, next to Questions 11–17.")
c.add("plan", "Millbrook Community Garden", letters("I"))
c.snip("Millbrook Community Garden")
places = ["tool shed", "compost bins", "herb beds", "children's corner", "greenhouse", "seed library", "picnic lawn"]
for n, (pl, a) in enumerate(zip(places, "FCHAIDB"), 11):
    c.q(n, f"{pl}  .........", "{n}")
    c.ans(n, a)
c.key("Answers")
c.group(11, 17, "plan_map_label_completion", letters("I"))

# 16 -- full four-part listening paper, 40 questions, table key by part
c = Case("h16-listening-full-40q.pdf", "listening", messy=True, font="sans", size=10.5, lead=1.25, margin=50,
         header="IELTS Listening — Practice Test C", pagenum="Page {p}", footer="Turn over »")
c.h("SECTION 1   Questions 1–10", align=0)
c.b("Questions 1–6")
c.p("Complete the form below. Write NO MORE THAN TWO WORDS AND/OR A NUMBER for each answer.")
c.b("RIVERSIDE SPORTS CENTRE – NEW MEMBER", align=1)
c.table([["Surname:", "1 ................"], ["Street:", "27 2 ................ Lane"],
         ["Postcode:", "3 ................"], ["Occupation:", "4 ................"],
         ["Preferred activity:", "5 ................"], ["Heard about us from:", "a 6 ................"]], [1.2, 2])
c.snip("Preferred activity", "Heard about us from")
for n, a in enumerate(["Pennington", "Orchard", "BR6 4TQ", "nurse", Alt("swimming / (the) pool", "swimming", "pool", "the pool"), "colleague"], 1):
    c.ans(n, a)
c.b("Questions 7–10")
c.p("Complete the sentences below. Write ONE WORD AND/OR A NUMBER for each answer.")
for n, (t, a) in enumerate([("The joining fee is £ .......... .", "35"), ("Members should bring a .......... on the first visit.", "photo"),
                             ("Classes are cancelled on public .......... .", "holidays"), ("Parking costs nothing after .......... pm.", Alt("6 / six", "6", "six"))], 7):
    c.q(n, t)
    c.ans(n, a)
c.br()
c.h("SECTION 2   Questions 11–20", align=0)
c.b("Questions 11–15")
c.p("Choose the correct letter, A, B or C.")
mcq_items(c, 11, [
    ("The museum's new wing was paid for mainly by", ["the city council.", "private donors.", "ticket sales."], "B"),
    ("On Fridays the building stays open until", ["six o'clock.", "eight o'clock.", "nine o'clock."], "C"),
    ("Visitors with large bags should", ["leave them in a locker.", "carry them in front.", "hand them to a guide."], "A"),
    ("The speaker says the café is best known for its", ["soup.", "cakes.", "local cheese."], "C"),
    ("This month's special display is about", ["weaving.", "clock making.", "early printing."], "B"),
], snip_opts=(1,))
c.b("Questions 16–20")
c.p("Label the map below. Write the correct letter, A–H, next to Questions 16–20.")
c.add("plan", "Ground Floor", letters("H"))
for n, (pl, a) in enumerate(zip(["cloakroom", "lecture theatre", "gift shop", "print room", "lift"], "DGAHB"), 16):
    c.q(n, pl)
    c.ans(n, a)
c.br()
c.h("SECTION 3   Questions 21–30", align=0)
c.b("Questions 21–26")
c.p("What do the students decide about each of the following parts of their project?")
c.p("Choose SIX answers from the box and write the correct letter, A–H, next to Questions 21–26.")
decisions = ["shorten it", "add a diagram", "rewrite it completely", "move it to the appendix", "check the figures",
             "ask the tutor", "leave it unchanged", "cut it out"]
c.box(["Decisions"] + [f"{l}  {t}" for l, t in zip("ABCDEFGH", decisions)], 0.7)
c.snip(decisions[2], decisions[3])
c.b("Parts of the project")
for n, (t, a) in enumerate(zip(["introduction", "literature review", "method", "questionnaire", "results", "conclusion"], "ACGDEB"), 21):
    c.q(n, t)
    c.ans(n, a)
c.b("Questions 27 and 28")
c.p("Choose TWO letters, A–E.")
c.p("Which TWO difficulties did the students have when collecting data?")
c.opts(list(zip("ABCDE", ["People were unwilling to stop.", "The recorder broke down.", "It rained for several days.",
                           "Some forms were lost.", "The sample was too young."])), snip=(0, 4))
c.ans("27&28", ["A", "C"])
c.b("Questions 29 and 30")
c.p("Choose TWO letters, A–E.")
c.p("Which TWO things does the tutor praise?")
c.opts(list(zip("ABCDE", ["the choice of topic", "the clear charts", "the length of the report",
                           "the honest discussion of limits", "the list of sources"])), snip=(0, 3))
c.ans("29&30", ["B", "D"])
c.snip("Which TWO difficulties did the students have", "Which TWO things does the tutor praise")
c.br()
c.h("SECTION 4   Questions 31–40", align=0)
c.b("Questions 31–40")
c.p("Complete the notes below. Write ONE WORD ONLY for each answer.")
c.b("The history of street lighting", align=1)
notes4 = [("Early methods", [("householders hung a .......... outside at night", "lantern"),
                             ("fuel was often fat from animals or ..........", "fish")]),
          ("The age of gas", [("gas was first produced by heating ..........", "coal"),
                              ("lamps were lit each evening by a .......... with a pole", "man"),
                              ("some people feared that pipes would ..........", "explode")]),
          ("Electricity", [("arc lamps were too .......... for narrow streets", "bright"),
                           ("later bulbs lasted longer and used less ..........", "power")]),
          ("Present concerns", [("light at night confuses migrating ..........", "birds"),
                                ("astronomers cannot see faint ..........", "stars"),
                                ("towns now dim lamps after ..........", "midnight")])]
n = 31
for head, items in notes4:
    c.b(head)
    for t, a in items:
        c.add("q", "•", t.replace("..........", f"{n} ..........", 1), 16)
        c.snip(t.split("..........")[0].strip())
        c.ans(n, a)
        n += 1
c.br().h("Listening Answer Key")
for part, lo, hi in [(1, 1, 10), (2, 11, 20), (3, 21, 30), (4, 31, 40)]:
    c.b(f"Section {part}")
    keys = [k for k in c.answers if lo <= int(k.split("&")[0]) <= hi]
    c.key_table(keys, 3)
c.forbidden += ["IELTS Listening — Practice Test C", "Turn over"]
c.group(1, 6, "form_completion")
c.group(7, 10, "sentence_completion")
c.group(11, 15, "single_choice", letters("C"))
c.group(16, 20, "plan_map_label_completion", letters("H"))
c.group(21, 26, "matching_features", letters("H"))
c.group(27, 28, "multiple_choice", letters("E"))
c.group(29, 30, "multiple_choice", letters("E"))
c.group(31, 40, "note_completion")


# 17/18 -- full three-passage reading paper, 40 questions
def full_paper(c):
    c.p("ACADEMIC READING", align=1)
    c.p("READING PASSAGE 1", align=0)
    c.i("You should spend about 20 minutes on Questions 1–13, which are based on Reading Passage 1 below.")
    c.passage(PENCIL, first_snips=(0, -1))
    c.gap()
    c.b("Questions 1–6")
    c.p("Do the following statements agree with the information given in Reading Passage 1?")
    c.p("In boxes 1–6 on your answer sheet, write TRUE, FALSE or NOT GIVEN.")
    tf_items(c, 1, [("The graphite found in England was unusually pure.", "TRUE"),
                    ("Early graphite sticks were clean to hold.", "FALSE"),
                    ("Conté received a prize from the French government.", "NOT GIVEN"),
                    ("Incense cedar grows in mountains in the west.", "TRUE"),
                    ("A firm that exhibited in Paris painted its best pencils yellow.", "TRUE"),
                    ("Marks made by pencil cannot be removed.", "FALSE")])
    c.b("Questions 7–13")
    c.p("Complete the notes below. Choose ONE WORD AND/OR A NUMBER from the passage for each answer.")
    c.b("The development of the pencil", align=1)
    for n, (t, a) in enumerate([("graphite first used for marking ..........", "sheep"),
                                ("users wrapped it in sheepskin or ..........", "string"),
                                ("year of Conté's new mixture: ..........", "1795"),
                                ("powder combined with .......... and heated", "clay"),
                                ("heating took place in a ..........", "kiln"),
                                ("American makers liked red ..........", "cedar"),
                                ("still used by surveyors and ..........", "carpenters")], 7):
        c.add("q", "•", t.replace("..........", f"{n} ..........", 1), 16)
        c.snip(t.split("..........")[0].strip())
        c.ans(n, a)
    c.br()
    c.p("READING PASSAGE 2", align=0)
    c.i("You should spend about 20 minutes on Questions 14–26, which are based on Reading Passage 2 below.")
    c.passage(OCTOPUS, label="{}", first_snips=(0, -1))
    c.br()
    c.b("Questions 14–19")
    c.p("Reading Passage 2 has six paragraphs, A–F.")
    c.p("Which paragraph contains the following information? Write the correct letter, A–F. NB You may use any letter more than once.")
    for n, (t, a) in enumerate([("an example of behaviour directed at certain people", "E"),
                                ("the reason young animals receive no instruction", "D"),
                                ("a precaution taken to avoid bias in research", "F"),
                                ("evidence that a limb can respond by itself", "B"),
                                ("a task that gets quicker with practice", "A"),
                                ("an idea about intelligence that the animal calls into question", "C")], 14):
        c.q(n, t)
        c.ans(n, a)
    c.b("Questions 20–23")
    c.p("Complete the summary below. Choose ONE WORD ONLY from the passage for each answer.")
    c.p("An octopus keeps most of its nerve cells in its 20 .......... . Its brain appears to give broad 21 .......... , while each 22 .......... is managed locally. Unlike crows, it usually lives a 23 .......... life.", justify=True)
    c.snip("An octopus keeps most of its nerve cells in its")
    for n, a in zip(range(20, 24), ["arms", "orders", "sucker", "solitary"]):
        c.ans(n, a)
    c.b("Questions 24–26")
    c.p("Answer the questions below. Choose NO MORE THAN TWO WORDS from the passage for each answer.")
    for n, (t, a) in enumerate([("What is placed inside the jar?", Alt("(a) crab", "crab", "a crab")),
                                ("What do some octopuses squirt at staff?", "water"),
                                ("What part of a tank might an octopus pull apart?", Alt("(the) filters", "filters", "the filters"))], 24):
        c.q(n, t)
        c.ans(n, a)
    c.br()
    c.p("READING PASSAGE 3", align=0)
    c.i("You should spend about 20 minutes on Questions 27–40, which are based on Reading Passage 3 below.")
    c.passage(ROOF, first_snips=(0, -1))
    c.gap()
    c.b("Questions 27–31")
    c.p("Choose the correct letter, A, B, C or D.")
    mcq_items(c, 27, [
        ("What does the writer say about the heat absorbed by dark roofs?", ["It is mostly lost to the sky.", "It affects both the building and the street.", "It is stored until winter.", "It matters only in warehouses."], "B"),
        ("How is the white coating described?", ["as a very inexpensive measure", "as an untested idea", "as a permanent solution", "as a source of glare"], "A"),
        ("Why has the benefit been smaller than expected?", ["The paint peels in rain.", "Owners refuse to use it.", "The surface soon becomes dirty.", "Trials were too short."], "C"),
        ("What do modellers say about temperate cities?", ["They should avoid pale roofs.", "They gain nothing overall.", "They need more heating than before.", "They usually come out ahead."], "D"),
        ("When is a grant most effective?", ["when it is large", "when it is paid in advance", "when it is compulsory", "when it covers cleaning"], "B")], snip_opts=(1,))
    c.b("Questions 32–36")
    c.p("Do the following statements agree with the claims of the writer in Reading Passage 3?")
    c.p("Write YES, NO or NOT GIVEN.")
    tf_items(c, 32, [("White coatings are probably the least costly answer to hot roofs.", "YES"),
                     ("The first supporters of the idea were right about the size of its effect.", "NO"),
                     ("Roof washing should be paid for from public funds.", "NOT GIVEN"),
                     ("There is no disadvantage to pale roofs in cold places.", "NO"),
                     ("White paint will one day replace air conditioning.", "NOT GIVEN")])
    c.b("Questions 37–40")
    c.p("Complete each sentence with the correct ending, A–F, below.")
    for n, (t, a) in enumerate([("A roof that is dark in summer", "C"), ("The warehouse trials", "E"), ("Soot on a white roof", "A"),
                                ("Some local councils", "F")], 37):
        c.q(n, t)
        c.ans(n, a)
    ends = ["reduces its ability to reflect.", "increased the cost of heating.", "may become hot enough to soften.",
            "have banned flat roofs.", "made upper rooms cooler.", "insist on pale colours for new flat roofs."]
    c.box([f"{l}  {t}" for l, t in zip("ABCDEF", ends)], 0.8, bold_first=False)
    c.snip(ends[1], ends[3], ends[5])
    c.br().h("Reading Answer Key")
    for p, lo, hi in [(1, 1, 13), (2, 14, 26), (3, 27, 40)]:
        c.b(f"Passage {p}")
        c.key_table([k for k in c.answers if lo <= int(k) <= hi], 4)
    for g in [(1, 6, "true_false_not_given"), (7, 13, "note_completion"),
              (14, 19, "matching_information", letters("F")), (20, 23, "summary_completion"), (24, 26, "short_answer"),
              (27, 31, "single_choice", letters("D")), (32, 36, "yes_no_not_given"),
              (37, 40, "matching_sentence_endings", letters("F"))]:
        c.group(*g)


full_paper(Case("h17-reading-full-40q.pdf", font="serif", size=11, lead=1.3, margin=60,
                header="Academic Reading Sample Paper", pagenum="{p}"))
full_paper(Case("h18-reading-full-split.pdf", messy=True, split=True, font="calibri", size=11, lead=1.15, margin=50,
                pagenum="Page {p} of the practice booklet"))

# 19 -- Chinese prep-school handout with watermark, footer advert, name line
c = Case("h19-chinese-handout.pdf", messy=True, font="sans", size=10.5, lead=1.45, margin=54, cjk="Hei",
         header="启航雅思培训中心 · 阅读专项训练（第3讲）", footer="内部资料 请勿外传 · 报名热线见前台", watermark="启航雅思")
c.p("姓名：__________      班级：__________      得分：__________")
c.passage(NOISE, label="{}.")
c.gap(10)
c.b("一、判断题（本大题共5小题）")
c.b("Questions 1-5")
c.p("阅读文章，判断下列说法是否与原文信息一致。一致填 TRUE，相反填 FALSE，未提及填 NOT GIVEN。")
tf_items(c, 1, [("Wrist recorders can detect disturbance in people who do not wake.", "TRUE"),
                ("Whitlock's volunteers were all students at the institute.", "NOT GIVEN"),
                ("Menon found large differences in reaction times between the two kinds of street.", "FALSE"),
                ("Ferrante's team examined records from more than a decade.", "TRUE"),
                ("Osei believes that rebuilding a road is cheaper than adding glass.", "FALSE")], "{n}、")
c.b("二、选择题")
c.b("Questions 6-8")
c.p("请从A、B、C、D四个选项中选出最佳答案。")
mcq_items(c, 6, [
    ("How long did Whitlock follow her volunteers?", ["a week", "a month", "a year", "twelve years"], "B"),
    ("Which remedy does Hale support?", ["a porous surface for roads", "higher barriers", "lower speed limits", "night-time road closures"], "A"),
    ("Where does Osei suggest putting bedrooms?", ["near the entrance", "on the top floor", "at the back", "below ground"], "C")],
    "{n}、", "{l}.", per_line=2, snip_opts=(0, 3))
c.key("参考答案", "{n}．{a}", per_line=4)
c.forbidden += ["启航雅思培训中心", "请勿外传"]
c.group(1, 5, "true_false_not_given")
c.group(6, 8, "single_choice", letters("D"))

# 20 -- Chinese handout: matching names + summary, STSong, 答案 with full-width dashes
c = Case("h20-chinese-matching-summary.pdf", messy=True, font="times", size=11, lead=1.3, margin=58, cjk="STSong-Light")
c.h("雅思阅读 Unit 6　人名配对与摘要填空", align=1)
c.passage(NOISE)
c.gap(10)
c.b("题型一：人名观点配对（Questions 1-4）")
c.p("将下列观点与相应的研究者配对，在横线上填写字母 A、B、C 或 D。每个字母可重复使用。")
for n, (t, a) in enumerate([("Night noise can affect the heart of someone who feels rested.", "A"),
                            ("How people perform the following day is what counts.", "B"),
                            ("Living by a main road is associated with a health problem.", "C"),
                            ("Walls may shift noise to people higher up.", "D")], 1):
    c.q(n, f"{t} ______", "{n}．")
    c.ans(n, a)
for l, name in zip("ABCD", ["Dana Whitlock", "Ravi Menon", "Lucia Ferrante", "Tomas Hale"]):
    c.add("q", f"{l}．", name, 28)
c.snip("Dana Whitlock", "Lucia Ferrante")
c.b("题型二：摘要填空（Questions 5-8）")
c.p("根据文章内容完成摘要，每空只填一个单词（ONE WORD ONLY）。")
c.p("Researchers can now record sleepers with devices worn on the (5)______ . In one study the heart rate increased when a (6)______ went by. Engineers may reduce (7)______ noise by changing the road, and households can fit a second pane of (8)______ .", justify=True)
c.snip("Researchers can now record sleepers with devices worn on the")
for n, a in zip(range(5, 9), ["wrist", "lorry", Alt("tyre / tire", "tyre", "tire"), "glass"]):
    c.ans(n, a)
c.br().h("答案")
c.key_line_list(["1—4：ABCD", "5．wrist　　6．lorry", "7．tyre / tire　　8．glass"])
c.group(1, 4, "matching_features", letters("D"))
c.group(5, 8, "summary_completion")


# ==========================================================================
# DOCX cases
# ==========================================================================
# d01 -- multi-level automatic numbering for questions and options
c = Case("d01-multilevel-autonumber.docx", font="calibri")
c.passage(BREAD)
c.br()
c.b("Questions 1–4")
c.p("Choose the correct letter, A, B, C or D.")
mc = [("What is needed to begin a starter?", ["flour and water only", "a packet of yeast", "sugar and milk", "a warm oven"], "A"),
      ("Why do bakers throw some of the starter away?", ["to save flour", "to keep it active", "to remove mould", "to weaken the acid"], "B"),
      ("What is one effect of the acids?", ["The crust is paler.", "The dough rises in an hour.", "The loaf keeps longer.", "Every batch is identical."], "C"),
      ("What does the writer say about health claims?", ["They are well proven.", "They come from factories.", "They are recent laws.", "They are not well supported."], "D")]
c.add("autoq", 1, [(s, o) for s, o, _ in mc])
for n, (s, o, a) in enumerate(mc, 1):
    c.snip(s, o[1], o[3])
    c.ans(n, a)
c.br().h("Answer Key")
c.key_table(list(c.answers), 2, head=("No.", "Answer"))
c.group(1, 4, "single_choice", letters("D"))

# d02 -- tab-separated layout, several options per line, tabbed key
c = Case("d02-tabbed-options.docx", messy=True, font="times")
c.passage(ROOF)
c.b("Questions 14-17")
c.p("Choose the correct letter A, B, C or D and write it in the space.")
for n, (s, o, a) in enumerate([
        ("Dark roofs can become hot enough to", ["crack glass", "soften", "catch fire", "bend steel"], "B"),
        ("The trials took place in a district of", ["offices", "schools", "warehouses", "flats"], "C"),
        ("A coating loses brightness within", ["two or three years", "a month", "ten years", "one winter"], "A"),
        ("Grants work best when paid", ["yearly", "in cash", "to tenants", "beforehand"], "D")], 14):
    c.add("tabline", [f"{n}.", f"{s} ........"])
    c.add("tabline", ["", f"A) {o[0]}", f"B) {o[1]}"])
    c.add("tabline", ["", f"C) {o[2]}", f"D) {o[3]}"])
    c.snip(s, o[1], o[3])
    c.ans(n, a)
c.b("Questions 18-21")
c.p("Are the following statements True (T), False (F) or Not Given (NG)?")
for n, (s, a) in enumerate([("A white layer is among the cheapest remedies.", "TRUE"),
                            ("Top floors became warmer during the trials.", "FALSE"),
                            ("The paint used in the trials was made locally.", "NOT GIVEN"),
                            ("Modellers think most temperate cities benefit.", "TRUE")], 18):
    c.add("tabline", [f"{n}.", f"{s}", "______"])
    c.snip(s)
    c.ans(n, a)
c.br().h("Answers:")
short = {"TRUE": "T", "FALSE": "F", "NOT GIVEN": "NG"}
items = [f"{k}. {short.get(v, v)}" for k, v in c.answers.items()]
for row in (items[:4], items[4:]):
    c.add("tabline", row)
    c.key_lines.append(" ".join(row))
c.group(14, 17, "single_choice", letters("D"))
c.group(18, 21, "true_false_not_given")

# d03 -- researcher list and word bank inside Word text boxes
c = Case("d03-textbox-lists.docx", messy=True, font="calibri")
c.passage(NOISE)
c.b("Questions 1–5")
c.p("Match each statement with the correct researcher, A–E.")
c.add("textbox", ["List of Researchers", "A  Whitlock", "B  Menon", "C  Ferrante", "D  Hale", "E  Osei"])
for n, (t, a) in enumerate([("Changes to a house can be cheaper than changes to a street.", "E"),
                            ("Volunteers' own reports did not match the measurements.", "A"),
                            ("Years of medical data show a small added risk.", "C"),
                            ("The road itself can be made quieter.", "D"),
                            ("Alertness next day matters more than brief reactions.", "B")], 1):
    c.q(n, t)
    c.ans(n, a)
c.snip("Whitlock", "Ferrante", "Osei")
c.b("Questions 6–9")
c.p("Complete the summary using words from the box. Write the correct letter, A–G.")
c.p("Recorders worn on the 6 ______ show that sleep can be disturbed. A passing lorry raises the heart 7 ______ . Some argue that tall 8 ______ only move noise upwards, and others advise moving the 9 ______ to the back of the home.")
c.add("textbox", ["A  barriers", "B  wrist", "C  kitchen", "D  rate", "E  bedrooms", "F  windows", "G  ankle"])
c.snip("Recorders worn on the", "barriers", "ankle")
for n, a in zip(range(6, 10), "BDAE"):
    c.ans(n, a)
c.key("Answer Key", "{n} {a}")
c.group(1, 5, "matching_features", letters("E"))
c.group(6, 9, "summary_completion", letters("G"))

# d04 -- multi-section: two-column question section, headers and footers
c = Case("d04-sections-two-column.docx", messy=True, font="serif",
         header="Sunrise Language School — Mock Exam B", footer="For classroom use only")
c.passage(MAPS)
c.add("section", 2)
c.b("Questions 1–5")
c.p("Do the following statements agree with the information in the passage? Write TRUE, FALSE or NOT GIVEN.")
tf_items(c, 1, [("Some map publishers went out of business.", "TRUE"),
                ("Walking clubs have banned the use of telephones.", "NOT GIVEN"),
                ("Printed atlases are carried by emergency services.", "TRUE"),
                ("Signals are always reliable in narrow gorges.", "FALSE"),
                ("Custom sheets make up most orders at one company.", "FALSE")], "({n})")
c.b("Questions 6–9")
c.p("Complete the sentences. Write NO MORE THAN TWO WORDS from the passage.")
for n, (t, a) in enumerate([("A sheet on a table lets the reader see the whole ______ .", "valley"),
                            ("A wrong turn at ______ may waste time.", "night"),
                            ("Pupils use a ruler and some ______ to plot routes.", "thread"),
                            ("Survivors now print on ______ paper.", "tear-resistant")], 6):
    c.q(n, t, "({n})")
    c.ans(n, a)
c.add("section", 1)
c.h("Answer Key")
c.key_table(list(c.answers), 3)
c.forbidden += ["Sunrise Language School", "For classroom use only"]
c.group(1, 5, "true_false_not_given")
c.group(6, 9, "sentence_completion")

# d05 -- Chinese DOCX: table completion and flow chart drawn as stacked cells
c = Case("d05-chinese-table-flow.docx", messy=True, font="calibri", cjk="宋体")
c.h("雅思阅读　图表题专项练习", align=1)
c.passage(ICE)
c.b("一、表格填空 Questions 1-6")
c.p("阅读文章，完成下表。每空不超过两个单词（NO MORE THAN TWO WORDS）。")
c.table([["阶段 Stage", "做法 Method", "问题或结果 Outcome"],
         ["harvest", "cutters pulled by a 1 ______ scored the pond", "blocks floated to a 2 ______"],
         ["storage", "gap between walls filled with 3 ______", "ice could last two 4 ______"],
         ["shipping", "cargo sent from Boston to 5 ______", "part of the load 6 ______"]], [1, 2.2, 2])
c.snip("cargo sent from Boston to", "scored the pond", "gap between walls filled with")
for n, a in enumerate(["horse", "ramp", "sawdust", "summers", "Calcutta", "melted"], 1):
    c.ans(n, a)
c.b("二、流程图填空 Questions 7-9")
c.p("Complete the flow-chart below. Write ONE WORD ONLY for each answer.")
c.add("stack", ["Pond water becomes polluted by 7 ______", "Scares about 8 ______ spread among buyers",
                "Customers turn to ice made in 9 ______"])
c.snip("Pond water becomes polluted by", "Customers turn to ice made in")
for n, a in zip(range(7, 10), ["sewage", "typhoid", "factories"]):
    c.ans(n, a)
c.key("参考答案", "{n}. {a}", per_line=3)
c.group(1, 6, "table_completion")
c.group(7, 9, "flowchart_completion")


# ==========================================================================
# PDF renderer
# ==========================================================================
def is_cjk(text):
    return any("\u3000" <= ch <= "\u9fff" or "\uff00" <= ch <= "\uffef" for ch in text)


class Drawing(Flowable):
    def __init__(self, height, painter):
        super().__init__()
        self.h, self.painter = height, painter

    def wrap(self, aw, ah):
        self.w = aw
        return aw, self.h

    def draw(self):
        self.painter(self.canv, self.w, self.h)


def pdf_blocks(case, width):
    th = case.theme
    reg, bold, ital = FONTS[th["font"]]
    size, cjk = th["size"], th.get("cjk", "STSong-Light")

    def para(text, font=reg, align=0, justify=False, size_=size, **kw):
        style = dict(fontName=font, fontSize=size_, leading=size_ * th["lead"], spaceAfter=th["space"],
                     alignment=4 if justify else align)
        style.update(kw)
        if is_cjk(text):
            style.update(fontName=cjk, wordWrap="CJK", alignment=align)
        markup = re.sub(r" {2,}", lambda m: "&nbsp;" * len(m.group()), escape(text))
        return Paragraph(markup, ParagraphStyle("s", **style))

    def grid_table(rows, widths, grid, w=width):
        total = sum(widths or [1] * len(rows[0]))
        widths = [w * x / total for x in (widths or [1] * len(rows[0]))]
        t = Table([[para(x, spaceAfter=1) for x in row] for row in rows], colWidths=widths)
        cmds = [("VALIGN", (0, 0), (-1, -1), "TOP")]
        if grid:
            cmds.append(("GRID", (0, 0), (-1, -1), 0.6, colors.black))
        t.setStyle(TableStyle(cmds))
        return [t, Spacer(1, 8)]

    out, cols = [], 1
    for kind, val in case.blocks:
        full = width if cols == 1 else (width - 18) / 2
        if kind == "h":
            out.append(para(val[0], bold, size_=size + 2.5, spaceBefore=6, **val[1]))
        elif kind == "p":
            out.append(para(val[0], **val[1]))
        elif kind == "b":
            out.append(para(val[0], bold, spaceBefore=6, **val[1]))
        elif kind == "i":
            out.append(para(val[0], ital, **val[1]))
        elif kind == "para":
            label, text = val
            out.append(para(f"{label}   {text}", justify=True))
        elif kind in ("q", "sub"):
            label, text = val[0], val[1]
            indent = val[2] if kind == "q" else 14
            base = 0 if kind == "q" else 20
            out.append(para(text, leftIndent=base + indent, bulletIndent=base, spaceAfter=3,
                            bulletText=label, bulletFontName=cjk if is_cjk(label) else reg, bulletFontSize=size))
        elif kind == "opts":
            pairs, indent, per_line = val
            if per_line == 1:
                for label, text in pairs:
                    out.append(para(text, leftIndent=indent + 20, bulletIndent=indent, spaceAfter=2,
                                    bulletText=label, bulletFontName=reg, bulletFontSize=size))
            else:
                cells = [f"{l} {t}" for l, t in pairs]
                rows = [cells[i:i + per_line] for i in range(0, len(cells), per_line)]
                out += grid_table(rows, None, False, full - 30)
        elif kind == "keyline":
            out.append(para(val[0]))
        elif kind == "box":
            lines, frac, bold_first = val
            cells = [[[para(x, bold if (i == 0 and bold_first) else reg, spaceAfter=2) for i, x in enumerate(lines)]]]
            t = Table(cells, colWidths=[full * frac])
            t.setStyle(TableStyle([("BOX", (0, 0), (-1, -1), 0.9, colors.black)]))
            out += [t, Spacer(1, 9)]
        elif kind == "table":
            out += grid_table(val[0], val[1], val[2], full)
        elif kind == "br":
            out.append(PageBreak())
        elif kind == "gap":
            out.append(Spacer(1, val[0]))
        elif kind == "cols":
            cols = val[0]
            out += [NextPageTemplate("two" if cols == 2 else "one"), PageBreak()]
        elif kind == "colbreak":
            from reportlab.platypus import FrameBreak
            out.append(FrameBreak())
        elif kind == "flow":
            out.append(Drawing(64 * len(val[0]), flow_painter(val[0], reg, size)))
        elif kind == "icehouse":
            out.append(Drawing(200, icehouse_painter(val[0], reg)))
        elif kind == "plan":
            out.append(Drawing(250, plan_painter(val[0], val[1], reg, bold)))
    return out


def flow_painter(boxes, font, size):
    def paint(c, w, h):
        y = h - 40
        for i, lines in enumerate(boxes):
            c.roundRect(50, y, w - 100, 38, 5)
            c.setFont(font, size)
            for j, line in enumerate(lines):
                c.drawCentredString(w / 2, y + 23 - j * 14, line)
            if i < len(boxes) - 1:
                c.line(w / 2, y, w / 2, y - 26)
                p = c.beginPath()
                p.moveTo(w / 2, y - 26)
                p.lineTo(w / 2 - 5, y - 17)
                p.lineTo(w / 2 + 5, y - 17)
                p.close()
                c.drawPath(p, fill=1)
            y -= 64
    return paint


def icehouse_painter(labels, font):
    def paint(c, w, h):
        x = w / 2 - 90
        c.rect(x, 20, 180, 110)
        c.rect(x + 16, 20, 148, 96)
        c.line(x - 14, 130, w / 2, 180)
        c.line(w / 2, 180, x + 194, 130)
        for i in range(3):
            for j in range(2):
                c.rect(x + 40 + i * 34, 24 + j * 28, 30, 24)
        for k in range(12):  # packing in the gap between the two walls
            c.circle(x + 8, 28 + k * 8, 1.5, fill=1)
            c.circle(x + 172, 28 + k * 8, 1.5, fill=1)
        c.line(x - 90, 20, x, 62)  # loading ramp
        c.line(x - 90, 20, x, 20)
        c.setFont(font, 10)
        for text, (tx, ty, px, py) in zip(labels, [(20, 120, x - 45, 41), (w - 100, 150, x + 172, 80),
                                                   (w - 100, 40, x + 130, 40)]):
            c.drawString(tx, ty, text)
            c.line(tx + (60 if tx < px else -3), ty + 3, px, py)
    return paint


def plan_painter(title, labels, font, bold):
    def paint(c, w, h):
        c.rect(30, 8, w - 60, h - 30)
        c.setFont(bold, 11)
        c.drawCentredString(w / 2, h - 14, title)
        c.setDash(4, 3)
        c.line(30, 92, w - 30, 92)
        c.line(w / 2, 8, w / 2, h - 22)
        c.setDash()
        spots = [(70, 190), (160, 160), (300, 195), (390, 150), (80, 115), (330, 108), (150, 48), (290, 55), (395, 36)]
        scale = w / 470
        for label, (x, y) in zip(labels, spots):
            c.rect(x * scale - 8, y - 7, 34, 24)
            c.setFont(bold, 12)
            c.drawCentredString(x * scale + 9, y, label)
        c.setFont(font, 9)
        c.drawString(w / 2 + 5, 12, "Main gate")
        c.drawString(36, h - 34, "N ↑")
    return paint


def render_pdf(case, path):
    th = case.theme
    W, H = th["page"]
    m = th["margin"]
    reg = FONTS[th["font"]][0]

    def decorate(c, doc):
        c.saveState()
        if th.get("watermark"):
            c.saveState()
            c.setFillColor(colors.Color(0.86, 0.86, 0.86))
            c.setFont(th["cjk"], 64)
            c.translate(W / 2, H / 2)
            c.rotate(35)
            c.drawCentredString(0, 0, th["watermark"])
            c.restoreState()
        small = lambda t: (th.get("cjk", "STSong-Light") if is_cjk(t) else reg, 8.5)
        if th.get("header"):
            c.setFont(*small(th["header"]))
            c.drawString(m, H - m + 14, th["header"])
            c.line(m, H - m + 10, W - m, H - m + 10)
        if th.get("footer"):
            c.setFont(*small(th["footer"]))
            c.drawString(m, m - 24, th["footer"])
        if th.get("pagenum"):
            c.setFont(reg, 9)
            c.drawRightString(W - m, m - 24, th["pagenum"].format(p=doc.page))
        c.restoreState()

    doc = BaseDocTemplate(str(path), pagesize=(W, H), title=path.stem)
    frame = lambda x, w, i: Frame(x, m, w, H - 2 * m, id=i, leftPadding=0, rightPadding=0)
    width = W - 2 * m
    cw = (width - 18) / 2
    doc.addPageTemplates([
        PageTemplate(id="one", frames=[frame(m, width, "f")], onPage=decorate),
        PageTemplate(id="two", frames=[frame(m, cw, "l"), frame(m + cw + 18, cw, "r")], onPage=decorate),
    ])
    doc.build(pdf_blocks(case, width))


# ==========================================================================
# DOCX renderer
# ==========================================================================
def render_docx(case, path):
    import docx
    from docx.enum.section import WD_SECTION
    from docx.enum.text import WD_BREAK
    from docx.oxml import OxmlElement, parse_xml
    from docx.oxml.ns import qn
    from docx.shared import Pt

    th = case.theme
    d = docx.Document()
    normal = d.styles["Normal"]
    normal.font.name = {"calibri": "Calibri", "times": "Times New Roman", "serif": "Cambria"}[th["font"]]
    normal.font.size = Pt(11)
    if th.get("cjk"):
        normal.element.rPr.rFonts.set(qn("w:eastAsia"), th["cjk"])
    if th.get("header"):
        d.sections[0].header.paragraphs[0].text = th["header"]
    if th.get("footer"):
        d.sections[0].footer.paragraphs[0].text = th["footer"]
    numbering = d.part.numbering_part.element

    def el(tag, **attrs):
        e = OxmlElement(tag)
        for k, v in attrs.items():
            e.set(qn(f"w:{k}"), str(v))
        return e

    def new_list(start):
        nid = 1 + max([int(n.get(qn("w:numId"))) for n in numbering.findall(qn("w:num"))] + [0])
        aid = 1 + max([int(n.get(qn("w:abstractNumId"))) for n in numbering.findall(qn("w:abstractNum"))] + [0])
        absn = el("w:abstractNum", abstractNumId=aid)
        for level, (fmt, text, first) in enumerate([("decimal", "%1.", start), ("upperLetter", "%2.", 1)]):
            lvl = el("w:lvl", ilvl=level)
            for tag, v in (("w:start", first), ("w:numFmt", fmt), ("w:lvlText", text)):
                lvl.append(el(tag, val=v))
            ppr = el("w:pPr")
            ppr.append(el("w:ind", left=720 * (level + 1), hanging=360))
            lvl.append(ppr)
            absn.append(lvl)
        numbering.insert(0, absn)
        num = el("w:num", numId=nid)
        num.append(el("w:abstractNumId", val=aid))
        numbering.append(num)
        return nid

    def listed(text, nid, level):
        p = d.add_paragraph(text)
        numPr = p._p.get_or_add_pPr().get_or_add_numPr()
        numPr.get_or_add_ilvl().val = level
        numPr.get_or_add_numId().val = nid

    def textbox(lines, idx):
        paras = "".join(f'<w:p><w:pPr><w:spacing w:after="0" w:line="240" w:lineRule="auto"/></w:pPr><w:r><w:t xml:space="preserve">{escape(x)}</w:t></w:r></w:p>' for x in lines)
        height = 18 * len(lines) + 16
        run = parse_xml(
            '<w:r xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" '
            'xmlns:v="urn:schemas-microsoft-com:vml" xmlns:w10="urn:schemas-microsoft-com:office:word">'
            f'<w:pict><v:shape id="box{idx}" type="#_x0000_t202" style="width:260pt;height:{height}pt">'
            f'<v:textbox><w:txbxContent>{paras}</w:txbxContent></v:textbox>'
            '<w10:wrap type="topAndBottom"/></v:shape></w:pict></w:r>')
        d.add_paragraph()._p.append(run)

    def table(rows, grid=True):
        t = d.add_table(rows=len(rows), cols=len(rows[0]))
        if grid:
            t.style = "Table Grid"
        for i, row in enumerate(rows):
            for j, text in enumerate(row):
                t.cell(i, j).text = text

    boxes = 0
    for kind, val in case.blocks:
        if kind == "h":
            p = d.add_heading(val[0], level=1)
            p.alignment = val[1].get("align")
        elif kind == "b":
            d.add_paragraph().add_run(val[0]).bold = True
        elif kind == "i":
            d.add_paragraph().add_run(val[0]).italic = True
        elif kind in ("p", "keyline"):
            d.add_paragraph(val[0])
        elif kind == "para":
            d.add_paragraph(f"{val[0]}   {val[1]}")
        elif kind == "q":
            p = d.add_paragraph(f"{val[0]}\t{val[1]}")
            p.paragraph_format.left_indent = Pt(val[2])
            p.paragraph_format.first_line_indent = Pt(-val[2])
        elif kind == "tabline":
            p = d.add_paragraph("\t".join(val[0]))
            stops = [36, 250] if len(val[0]) == 3 and val[0][0] == "" else [36, 360] if len(val[0]) == 3 else \
                [36] if len(val[0]) == 2 else [110, 220, 330]
            for s in stops:
                p.paragraph_format.tab_stops.add_tab_stop(Pt(s))
        elif kind == "table":
            table(val[0], val[2])
        elif kind == "autoq":
            start, items = val
            nid = new_list(start)
            for stem, options in items:
                listed(stem, nid, 0)
                for o in options:
                    listed(o, nid, 1)
        elif kind == "textbox":
            boxes += 1
            textbox(val[0], boxes)
        elif kind == "stack":
            for i, text in enumerate(val[0]):
                if i:
                    d.add_paragraph("↓").alignment = 1
                table([[text]])
        elif kind == "br":
            d.add_paragraph().add_run().add_break(WD_BREAK.PAGE)
        elif kind == "section":
            s = d.add_section(WD_SECTION.CONTINUOUS)
            sp = s._sectPr
            for old in sp.findall(qn("w:cols")):
                sp.remove(old)
            sp.append(el("w:cols", num=val[0], space=425))
        elif kind == "gap":
            d.add_paragraph()
        else:
            raise ValueError(f"{case.file}: no DOCX rendering for {kind}")
    fixed = datetime.datetime(2026, 1, 1)
    d.core_properties.created = fixed
    d.core_properties.modified = fixed
    buf = io.BytesIO()
    d.save(buf)
    with zipfile.ZipFile(buf) as src, zipfile.ZipFile(path, "w") as dst:
        for info in src.infolist():
            if info.filename == "docProps/thumbnail.jpeg":
                continue
            zi = zipfile.ZipInfo(info.filename, date_time=(2026, 1, 1, 0, 0, 0))
            zi.compress_type = zipfile.ZIP_DEFLATED
            data = src.read(info.filename)
            if info.filename == "_rels/.rels":
                data = re.sub(rb'<Relationship [^>]*thumbnail\.jpeg"\s*/>', b"", data)
            dst.writestr(zi, data)


# ==========================================================================
# Verification
# ==========================================================================
def squash(t):
    return "".join(t.split())


def extracted(path):
    """(body text with page furniture intact, answer numbers of auto lists)."""
    if path.suffix == ".pdf":
        import pypdfium2 as pdfium
        doc = pdfium.PdfDocument(str(path))
        return "\n".join(page.get_textpage().get_text_range() for page in doc)
    from xml.etree import ElementTree as ET
    w = "{http://schemas.openxmlformats.org/wordprocessingml/2006/main}"
    with zipfile.ZipFile(path) as z:
        roots = [ET.fromstring(z.read(n)) for n in sorted(z.namelist())
                 if re.match(r"word/(document|header\d*|footer\d*)\.xml$", n)]
    return "\n".join("".join(t.text or "" for t in p.iter(f"{w}t")) for root in roots for p in root.iter(f"{w}p"))


def verify(manifest):
    problems = []
    passages = {title: paras for title, paras in (MARSH, PENCIL, NOISE, OCTOPUS, ICE, MAPS, ROOF, BREAD)}
    for case, entry in zip(CASES, manifest):
        bad = lambda m: problems.append(f"{case.file}: {m}")
        text = squash(extracted(OUT / case.file))
        for field in ("snippets", "passageSnippets", "forbidden"):
            for s in entry[field]:
                if squash(s) not in text:
                    bad(f"{field} not in document text: {s!r}")
        body = squash(" ".join(" ".join(p) for t, p in passages.items() if squash(t) in text))
        for s in entry["snippets"]:
            if len(s) > 18 and squash(s) in body:
                bad(f"question snippet also occurs in passage: {s!r}")
        for s in entry["passageSnippets"]:
            if squash(s) not in body:
                bad(f"passage snippet not from a passage: {s!r}")
        for s in entry["forbidden"]:
            if squash(s) in body or any(squash(s) in squash(q) for q in entry["snippets"]):
                bad(f"forbidden text is legitimate content: {s!r}")
        for line in entry["keyLines"]:
            # Text extraction may reorder table cells; require every token.
            missing = [tok for tok in line.split() if tok not in text]
            if missing:
                bad(f"key line not in document: {line!r} {missing}")
        # The leak check must not be able to fire on legitimate content.
        keys = [squash(k) for k in entry["keyLines"]]
        for needle in (keys if len(keys) == 1 else [a + b for a, b in zip(keys, keys[1:])]):
            if needle in body or any(needle in squash(s) for s in entry["snippets"]):
                bad(f"key needle occurs in legitimate content: {needle!r}")
        numbers = sorted(n for g in entry["groups"] for n in range(g["start"], g["end"] + 1))
        if len(numbers) != len(set(numbers)):
            bad("groups overlap")
        answered = sorted(int(n) for k in entry["answers"] for n in k.split("&"))
        if answered != numbers:
            bad(f"answers do not cover the groups exactly: {sorted(set(numbers) ^ set(answered))}")
        for g in entry["groups"]:
            for k, v in entry["answers"].items():
                if not g["start"] <= int(k.split("&")[0]) <= g["end"]:
                    continue
                values = v if isinstance(v, list) else [v]
                task = g["taskType"]
                if "optionLabels" in g:
                    ok = all(x in g["optionLabels"] for x in values)
                elif task == "true_false_not_given":
                    ok = values[0] in ("TRUE", "FALSE", "NOT GIVEN")
                elif task == "yes_no_not_given":
                    ok = values[0] in ("YES", "NO", "NOT GIVEN")
                elif case.modality == "reading":
                    # Completion answers must be recoverable from the passage.
                    words = set(re.findall(r"[\w'-]+", " ".join(
                        " ".join(p) for t, p in passages.items() if squash(t) in text).lower().replace("-", " ")))
                    ok = any(all(tok in words for tok in x.lower().replace("-", " ").split()) for x in values)
                else:
                    ok = bool(values[0])
                if not ok:
                    bad(f"Q{k} answer {v!r} inconsistent with {task}")
    size = sum(f.stat().st_size for f in OUT.iterdir())
    if size >= 1_500_000:
        problems.append(f"fixture size {size} exceeds 1.5 MB")
    return problems, size


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    manifest = [c.manifest() for c in CASES]
    if "--verify" not in sys.argv:
        for case in CASES:
            path = OUT / case.file
            (render_docx if path.suffix == ".docx" else render_pdf)(case, path)
        (OUT / "manifest.json").write_text(
            json.dumps({"version": 1, "cases": manifest}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    elif json.loads((OUT / "manifest.json").read_text(encoding="utf-8"))["cases"] != manifest:
        sys.exit("manifest.json is stale")
    problems, size = verify(manifest)
    for p in problems:
        print("PROBLEM", p)
    messy = sum(c.messy for c in CASES)
    print(f"{len(CASES)} cases ({messy} messy), {sum(len(c.answers) for c in CASES)} key entries, {size} bytes")
    sys.exit(1 if problems else 0)


if __name__ == "__main__":
    main()
