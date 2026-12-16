// A small, forgiving LaTeX math parser. It covers the commands and
// environments agents write in prose, never throws on unexpected input, and
// turns anything it does not know into visible source text.

export type AtomKind = "ord" | "bin" | "rel" | "open" | "close" | "punct" | "op" | "inner";

export type Variant = "it" | "rm" | "bf" | "bfit" | "bb" | "cal" | "frak" | "sf" | "tt";

export type Align = "l" | "c" | "r";

export interface SymNode {
  type: "sym";
  text: string;
  kind: AtomKind;
  italic?: boolean;
  variant?: Variant;
  bigop?: boolean;
  limitsDefault?: boolean;
  func?: boolean;
  size?: number;
}

export type MathNode =
  | { type: "row"; items: MathNode[] }
  | SymNode
  | { type: "space"; width: number }
  | { type: "text"; text: string; variant?: Variant }
  | { type: "frac"; num: MathNode; den: MathNode; display?: boolean }
  | { type: "binom"; top: MathNode; bottom: MathNode }
  | { type: "sqrt"; body: MathNode; index?: MathNode }
  | { type: "scripts"; base: MathNode; sub?: MathNode; sup?: MathNode; limits?: boolean }
  | { type: "limits"; base: MathNode; over?: MathNode; under?: MathNode }
  | { type: "style"; variant: Variant; body: MathNode }
  | { type: "styleSize"; display: boolean; body: MathNode; small?: boolean }
  | { type: "accent"; mark: string; body: MathNode; wide?: boolean }
  | { type: "line"; side: "over" | "under"; body: MathNode }
  | { type: "brace"; side: "over" | "under"; body: MathNode; label?: MathNode }
  | { type: "delim"; open: string; close: string; body: MathNode }
  | {
      type: "grid";
      rows: MathNode[][];
      aligns: Align[];
      mode: "matrix" | "align" | "array" | "cases";
      delimiters: [string, string];
      small?: boolean;
    }
  | { type: "phantom"; body: MathNode }
  | { type: "boxed"; body: MathNode }
  | { type: "color"; color: string; body: MathNode }
  | { type: "cancel"; body: MathNode; style: "" | "back" | "cross" }
  | { type: "break" }
  | { type: "align" }
  | { type: "raw"; text: string };

// ------------------------------------------------------------------ tables

// [glyph, italic] for the Greek letters and letter-like commands.
const LETTER_SYMBOLS: Record<string, readonly [string, boolean]> = {
  alpha: ["α", true],
  beta: ["β", true],
  gamma: ["γ", true],
  delta: ["δ", true],
  epsilon: ["ϵ", true],
  varepsilon: ["ε", true],
  zeta: ["ζ", true],
  eta: ["η", true],
  theta: ["θ", true],
  vartheta: ["ϑ", true],
  iota: ["ι", true],
  kappa: ["κ", true],
  varkappa: ["ϰ", true],
  lambda: ["λ", true],
  mu: ["μ", true],
  nu: ["ν", true],
  xi: ["ξ", true],
  omicron: ["ο", true],
  pi: ["π", true],
  varpi: ["ϖ", true],
  rho: ["ρ", true],
  varrho: ["ϱ", true],
  sigma: ["σ", true],
  varsigma: ["ς", true],
  tau: ["τ", true],
  upsilon: ["υ", true],
  phi: ["ϕ", true],
  varphi: ["φ", true],
  chi: ["χ", true],
  psi: ["ψ", true],
  omega: ["ω", true],
  Alpha: ["Α", false],
  Beta: ["Β", false],
  Gamma: ["Γ", false],
  Delta: ["Δ", false],
  Epsilon: ["Ε", false],
  Zeta: ["Ζ", false],
  Eta: ["Η", false],
  Theta: ["Θ", false],
  Iota: ["Ι", false],
  Kappa: ["Κ", false],
  Lambda: ["Λ", false],
  Mu: ["Μ", false],
  Nu: ["Ν", false],
  Xi: ["Ξ", false],
  Omicron: ["Ο", false],
  Pi: ["Π", false],
  Rho: ["Ρ", false],
  Sigma: ["Σ", false],
  Tau: ["Τ", false],
  Upsilon: ["Υ", false],
  Phi: ["Φ", false],
  Chi: ["Χ", false],
  Psi: ["Ψ", false],
  Omega: ["Ω", false],
  varGamma: ["Γ", true],
  varDelta: ["Δ", true],
  varTheta: ["Θ", true],
  varLambda: ["Λ", true],
  varXi: ["Ξ", true],
  varPi: ["Π", true],
  varSigma: ["Σ", true],
  varUpsilon: ["Υ", true],
  varPhi: ["Φ", true],
  varPsi: ["Ψ", true],
  varOmega: ["Ω", true],
  ell: ["ℓ", true],
  hbar: ["ℏ", false],
  imath: ["ı", true],
  jmath: ["ȷ", true],
  wp: ["℘", false],
  Re: ["ℜ", false],
  Im: ["ℑ", false],
  aleph: ["ℵ", false],
  beth: ["ℶ", false],
  gimel: ["ℷ", false],
  daleth: ["ℸ", false],
  mho: ["℧", false],
};

const BINARY_SYMBOLS: Record<string, string> = {
  pm: "±",
  mp: "∓",
  times: "×",
  div: "÷",
  cdot: "⋅",
  centerdot: "⋅",
  ast: "∗",
  star: "⋆",
  circ: "∘",
  bullet: "∙",
  cap: "∩",
  cup: "∪",
  wedge: "∧",
  land: "∧",
  vee: "∨",
  lor: "∨",
  setminus: "∖",
  smallsetminus: "∖",
  oplus: "⊕",
  ominus: "⊖",
  otimes: "⊗",
  oslash: "⊘",
  odot: "⊙",
  triangleleft: "◁",
  triangleright: "▷",
  bigtriangleup: "△",
  bigtriangledown: "▽",
  uplus: "⊎",
  sqcap: "⊓",
  sqcup: "⊔",
  amalg: "⨿",
  wr: "≀",
  diamond: "⋄",
  dagger: "†",
  ddagger: "‡",
  ltimes: "⋉",
  rtimes: "⋊",
  curlywedge: "⋏",
  curlyvee: "⋎",
  dotplus: "∔",
  divideontimes: "⋇",
  barwedge: "⊼",
  veebar: "⊻",
  doublebarwedge: "⩞",
  circledast: "⊛",
  circledcirc: "⊜",
  circleddash: "⊝",
  boxplus: "⊞",
  boxminus: "⊟",
  boxtimes: "⊠",
  boxdot: "⊡",
  and: "∧",
  or: "∨",
};

const RELATION_SYMBOLS: Record<string, string> = {
  ne: "≠",
  neq: "≠",
  le: "≤",
  leq: "≤",
  ge: "≥",
  geq: "≥",
  leqslant: "⩽",
  geqslant: "⩾",
  eqslantless: "⪕",
  eqslantgtr: "⪖",
  ll: "≪",
  gg: "≫",
  prec: "≺",
  succ: "≻",
  preceq: "⪯",
  succeq: "⪰",
  preccurlyeq: "⪯",
  succcurlyeq: "⪰",
  curlyeqprec: "≼",
  curlyeqsucc: "≽",
  precsim: "≾",
  succsim: "≿",
  lesssim: "≲",
  gtrsim: "≳",
  nless: "≮",
  ngtr: "≯",
  nleq: "≰",
  ngeq: "≱",
  nsim: "≁",
  nequiv: "≢",
  ncong: "≇",
  nprec: "⊀",
  nsucc: "⊁",
  lessgtr: "≶",
  gtrless: "≷",
  approx: "≈",
  approxeq: "≊",
  sim: "∼",
  simeq: "≃",
  cong: "≅",
  equiv: "≡",
  propto: "∝",
  asymp: "≍",
  doteq: "≐",
  triangleq: "≜",
  in: "∈",
  ni: "∋",
  owns: "∋",
  notin: "∉",
  subset: "⊂",
  supset: "⊃",
  subseteq: "⊆",
  supseteq: "⊇",
  subsetneq: "⊊",
  supsetneq: "⊋",
  nsubseteq: "⊈",
  nsupseteq: "⊉",
  nsubset: "⊄",
  nsupset: "⊅",
  sqsubset: "⊏",
  sqsupset: "⊐",
  sqsubseteq: "⊑",
  sqsupseteq: "⊒",
  parallel: "∥",
  nparallel: "∦",
  perp: "⊥",
  mid: "∣",
  nmid: "∤",
  models: "⊨",
  vdash: "⊢",
  dashv: "⊣",
  to: "→",
  gets: "←",
  rightarrow: "→",
  leftarrow: "←",
  leftrightarrow: "↔",
  Rightarrow: "⇒",
  Leftarrow: "⇐",
  Leftrightarrow: "⇔",
  implies: "⇒",
  impliedby: "⇐",
  iff: "⇔",
  mapsto: "↦",
  longrightarrow: "⟶",
  longleftarrow: "⟵",
  longleftrightarrow: "⟷",
  Longrightarrow: "⟹",
  Longleftarrow: "⟸",
  Longleftrightarrow: "⟺",
  uparrow: "↑",
  downarrow: "↓",
  updownarrow: "↕",
  Uparrow: "⇑",
  Downarrow: "⇓",
  Updownarrow: "⇕",
  nearrow: "↗",
  searrow: "↘",
  swarrow: "↙",
  nwarrow: "↖",
  hookrightarrow: "↪",
  hookleftarrow: "↩",
  rightharpoonup: "⇀",
  rightharpoondown: "⇁",
  leftharpoonup: "↼",
  leftharpoondown: "↽",
  rightleftharpoons: "⇌",
  leftrightharpoons: "⇋",
  rightleftharpoonsupdown: "⇌",
  bowtie: "⋈",
  smile: "⌣",
  frown: "⌢",
  vDash: "⊨",
  Vdash: "⊩",
  Vvdash: "⊪",
  nvdash: "⊬",
  nvDash: "⊭",
  nVdash: "⊮",
  nVDash: "⊯",
  colonequals: "≔",
};

const ORDINARY_SYMBOLS: Record<string, string> = {
  infty: "∞",
  emptyset: "∅",
  varnothing: "∅",
  forall: "∀",
  exists: "∃",
  nexists: "∄",
  neg: "¬",
  lnot: "¬",
  nabla: "∇",
  partial: "∂",
  top: "⊤",
  bot: "⊥",
  angle: "∠",
  measuredangle: "∡",
  sphericalangle: "∢",
  triangle: "△",
  square: "□",
  blacksquare: "■",
  lozenge: "◊",
  blacklozenge: "◆",
  checkmark: "✓",
  prime: "′",
  backprime: "‵",
  degree: "°",
  eth: "ð",
  clubsuit: "♣",
  diamondsuit: "♢",
  heartsuit: "♥",
  spadesuit: "♠",
  flat: "♭",
  natural: "♮",
  sharp: "♯",
  earth: "♁",
  male: "♂",
  female: "♀",
  sun: "☉",
  moon: "☾",
  copyright: "©",
  registered: "®",
  pounds: "£",
  yen: "¥",
  euro: "€",
  cent: "¢",
  slash: "/",
  backslash: "\\",
  ldots: "…",
  dots: "…",
  cdots: "⋯",
  dotsb: "⋯",
  dotsc: "…",
  dotsi: "⋯",
  dotso: "…",
  vdots: "⋮",
  ddots: "⋱",
  iddots: "⋰",
  colon: ":",
  vert: "|",
  Vert: "‖",
  lvert: "|",
  rvert: "|",
  lVert: "‖",
  rVert: "‖",
  langle: "⟨",
  rangle: "⟩",
  lceil: "⌈",
  rceil: "⌉",
  lfloor: "⌊",
  rfloor: "⌋",
  lbrace: "{",
  rbrace: "}",
  lbrack: "[",
  rbrack: "]",
  lparen: "(",
  rparen: ")",
  llbracket: "⟦",
  rrbracket: "⟧",
  ulcorner: "⌜",
  urcorner: "⌝",
  llcorner: "⌞",
  lrcorner: "⌟",
};

const BIG_OPERATORS: Record<string, readonly [string, boolean]> = {
  sum: ["∑", true],
  prod: ["∏", true],
  coprod: ["∐", true],
  bigcup: ["⋃", true],
  bigcap: ["⋂", true],
  bigvee: ["⋁", true],
  bigwedge: ["⋀", true],
  bigoplus: ["⨁", true],
  bigotimes: ["⨂", true],
  bigodot: ["⨀", true],
  biguplus: ["⨄", true],
  bigsqcup: ["⨆", true],
  int: ["∫", false],
  iint: ["∬", false],
  iiint: ["∭", false],
  iiiint: ["⨌", false],
  idotsint: ["∫", false],
  oint: ["∮", false],
  oiint: ["∯", false],
  oiiint: ["∰", false],
};

const NAMED_OPERATORS: Record<string, boolean> = {
  arcsin: false,
  arccos: false,
  arctan: false,
  arg: false,
  cos: false,
  cosh: false,
  cot: false,
  coth: false,
  csc: false,
  deg: false,
  det: true,
  dim: false,
  exp: false,
  gcd: true,
  hom: false,
  inf: true,
  ker: false,
  lg: false,
  lim: true,
  liminf: true,
  limsup: true,
  ln: false,
  log: false,
  max: true,
  min: true,
  Pr: true,
  sec: false,
  sin: false,
  sinh: false,
  sup: true,
  tan: false,
  tanh: false,
  argmax: true,
  argmin: true,
};

const ACCENTS: Record<string, readonly [string, boolean]> = {
  hat: ["ˆ", false],
  widehat: ["ˆ", true],
  tilde: ["˜", false],
  widetilde: ["˜", true],
  bar: ["¯", false],
  vec: ["→", false],
  dot: ["˙", false],
  ddot: ["¨", false],
  dddot: ["⃛", false],
  check: ["ˇ", false],
  breve: ["˘", false],
  acute: ["´", false],
  grave: ["`", false],
  mathring: ["˚", false],
  overrightarrow: ["⟶", true],
  overleftarrow: ["⟵", true],
};

const VARIANTS: Record<string, Variant> = {
  mathbb: "bb",
  Bbb: "bb",
  mathcal: "cal",
  mathscr: "cal",
  mathfrak: "frak",
  mathbf: "bf",
  mathrm: "rm",
  mathit: "it",
  mathnormal: "it",
  mathsf: "sf",
  mathtt: "tt",
  boldsymbol: "bfit",
  bm: "bfit",
  bold: "bfit",
};

const TEXT_VARIANTS: Record<string, Variant | undefined> = {
  text: undefined,
  textnormal: undefined,
  textrm: undefined,
  textup: undefined,
  mbox: undefined,
  hbox: undefined,
  textbf: "bf",
  textit: "it",
  textsl: "it",
  textsf: "sf",
  texttt: "tt",
};

const STYLE_SIZES: Record<string, boolean> = {
  displaystyle: true,
  textstyle: false,
};

const SPACES: Record<string, number> = {
  ",": 0.1667,
  ":": 0.2222,
  ">": 0.2222,
  ";": 0.2778,
  "!": -0.1667,
  " ": 0.25,
  quad: 1,
  qquad: 2,
  enspace: 0.5,
  thinspace: 0.1667,
  medspace: 0.2222,
  thickspace: 0.2778,
  negthinspace: -0.1667,
};

const NEGATED: Record<string, string> = {
  "=": "≠",
  "∈": "∉",
  "∋": "∌",
  "<": "≮",
  ">": "≯",
  "≤": "≰",
  "≥": "≱",
  "≈": "≉",
  "≡": "≢",
  "∼": "≁",
  "≃": "≄",
  "≅": "≇",
  "⊂": "⊄",
  "⊆": "⊈",
  "⊃": "⊅",
  "⊇": "⊉",
  "∃": "∄",
  "∣": "∤",
  "∥": "∦",
  "⊨": "⊭",
  "⊢": "⊬",
  "→": "↛",
  "←": "↚",
  "↔": "↮",
  "⇒": "⇏",
  "⇐": "⇍",
  "⇔": "⇎",
  "≺": "⊀",
  "≻": "⊁",
  "⪯": "⋠",
  "⪰": "⋡",
  "≪": "≪̸",
  "≫": "≫̸",
};

const DELIMITER_COMMANDS: Record<string, string> = {
  "{": "{",
  "}": "}",
  lbrace: "{",
  rbrace: "}",
  "[": "[",
  "]": "]",
  lbrack: "[",
  rbrack: "]",
  lparen: "(",
  rparen: ")",
  "|": "‖",
  vert: "|",
  lvert: "|",
  rvert: "|",
  "\\": "‖",
  Vert: "‖",
  lVert: "‖",
  rVert: "‖",
  langle: "⟨",
  rangle: "⟩",
  lfloor: "⌊",
  rfloor: "⌋",
  lceil: "⌈",
  rceil: "⌉",
  llbracket: "⟦",
  rrbracket: "⟧",
  ulcorner: "⌜",
  urcorner: "⌝",
  llcorner: "⌞",
  lrcorner: "⌟",
  backslash: "\\",
  uparrow: "↑",
  downarrow: "↓",
  updownarrow: "↕",
  Uparrow: "⇑",
  Downarrow: "⇓",
  Updownarrow: "⇕",
};

const MATRIX_DELIMITERS: Record<string, [string, string]> = {
  matrix: ["", ""],
  "matrix*": ["", ""],
  smallmatrix: ["", ""],
  pmatrix: ["(", ")"],
  bmatrix: ["[", "]"],
  Bmatrix: ["{", "}"],
  vmatrix: ["|", "|"],
  Vmatrix: ["‖", "‖"],
};

interface ExprOptions {
  stopChar?: string;
  stopRight?: boolean;
  stopCell?: boolean;
}

function sym(text: string, kind: AtomKind, extra: Partial<SymNode> = {}): SymNode {
  return { type: "sym", text, kind, ...extra };
}

function own<T>(table: Record<string, T>, key: string): T | undefined {
  return Object.hasOwn(table, key) ? table[key] : undefined;
}

interface Glyph {
  text: string;
  kind: AtomKind;
  italic?: boolean;
  bigop?: boolean;
  limitsDefault?: boolean;
  variant?: Variant;
}

function singleChar(c: string): Glyph {
  switch (c) {
    case "+":
      return { text: "+", kind: "bin" };
    case "-":
      return { text: "−", kind: "bin" };
    case "*":
    case "∗":
      return { text: "∗", kind: "bin" };
    case "/":
      return { text: "/", kind: "ord" };
    case "=":
      return { text: "=", kind: "rel" };
    case "<":
    case ">":
      return { text: c, kind: "rel" };
    case "≤":
    case "≥":
    case "≠":
    case "≈":
    case "≡":
    case "∼":
    case "≃":
    case "≅":
    case "∈":
    case "∉":
    case "∋":
    case "⊂":
    case "⊃":
    case "⊆":
    case "⊇":
    case "→":
    case "←":
    case "↔":
    case "⇒":
    case "⇐":
    case "⇔":
    case "↦":
    case "⟶":
    case "⟵":
    case "⟷":
    case "⟹":
    case "⟸":
    case "⟺":
    case "≪":
    case "≫":
    case "⊥":
    case "∥":
    case "∣":
    case "∤":
    case "∝":
    case "≔":
    case "≜":
    case "≐":
    case "≍":
    case "≺":
    case "≻":
    case "⪯":
    case "⪰":
    case "⊢":
    case "⊣":
    case "⊨":
      return { text: c, kind: "rel" };
    case "×":
    case "·":
    case "⋅":
    case "÷":
    case "±":
    case "∓":
    case "∘":
    case "⊕":
    case "⊗":
    case "⊙":
    case "∧":
    case "∨":
    case "∩":
    case "∪":
      return { text: c, kind: "bin" };
    case "(":
    case "[":
    case "{":
    case "⟨":
    case "⌈":
    case "⌊":
    case "⟦":
    case "⌜":
    case "⌞":
      return { text: c === "{" ? "{" : c, kind: "open" };
    case ")":
    case "]":
    case "}":
    case "⟩":
    case "⌉":
    case "⌋":
    case "⟧":
    case "⌝":
    case "⌟":
      return { text: c, kind: "close" };
    case ",":
    case ";":
    case ":":
    case ".":
      return { text: c, kind: "punct" };
    case "|":
      return { text: "|", kind: "ord" };
    case "∞":
    case "∂":
    case "∇":
    case "∀":
    case "∃":
    case "∄":
    case "∅":
    case "¬":
    case "ℏ":
    case "ℓ":
    case "ℜ":
    case "ℑ":
    case "ℵ":
    case "…":
    case "⋯":
    case "⋮":
    case "⋱":
    case "′":
      return { text: c, kind: "ord" };
    case "∑":
    case "∏":
    case "∐":
    case "⋃":
    case "⋂":
    case "⨁":
    case "⨂":
    case "⨀":
    case "∫":
    case "∬":
    case "∭":
    case "∮":
      return { text: c, kind: "op", bigop: true, limitsDefault: c !== "∫" && c !== "∬" && c !== "∭" && c !== "∮" };
    case "!":
    case "?":
      return { text: c, kind: "ord" };
    default:
      return { text: c, kind: "ord" };
  }
}

function unicodeChar(c: string): Glyph {
  const known = singleChar(c);
  if (known.text !== c || known.kind !== "ord") return known;
  if (/[A-Za-z]/.test(c)) return { text: c, kind: "ord", italic: true };
  if (/[\u0370-\u03ff\u1f00-\u1fff]/.test(c)) {
    // Lowercase Greek variables are italic; uppercase Greek is upright.
    const upper = /\p{Lu}/u.test(c);
    return { text: c, kind: "ord", italic: !upper };
  }
  if (/\p{L}/u.test(c)) return { text: c, kind: "ord" };
  return known;
}

class Parser {
  private pos = 0;
  private readonly src: string;

  constructor(source: string) {
    this.src = source;
  }

  parse(): MathNode {
    const body = this.parseExpression({});
    return body;
  }

  private get eof(): boolean {
    return this.pos >= this.src.length;
  }

  private skipSpace(): void {
    while (this.pos < this.src.length) {
      const c = this.src.charCodeAt(this.pos);
      if (c === 32 || c === 9 || c === 10 || c === 13) this.pos++;
      else break;
    }
  }

  private peekCommand(): { name: string; len: number } | null {
    if (this.src[this.pos] !== "\\") return null;
    const next = this.src[this.pos + 1];
    if (next === undefined) return { name: "", len: 1 };
    if (/[A-Za-z]/.test(next)) {
      let j = this.pos + 1;
      while (j < this.src.length && /[A-Za-z]/.test(this.src[j])) j++;
      return { name: this.src.slice(this.pos + 1, j), len: j - this.pos };
    }
    return { name: next, len: 2 };
  }

  private startsWithCommand(name: string): boolean {
    const cmd = this.peekCommand();
    return cmd !== null && cmd.name === name;
  }

  private skipOptionalBracket(): void {
    this.skipSpace();
    if (this.src[this.pos] !== "[") return;
    const close = this.src.indexOf("]", this.pos + 1);
    if (close < 0) return;
    this.pos = close + 1;
  }

  private parseExpression(opts: ExprOptions): MathNode {
    const items: MathNode[] = [];
    while (this.pos < this.src.length) {
      this.skipSpace();
      if (this.eof) break;
      const c = this.src[this.pos];
      if (opts.stopChar && c === opts.stopChar) break;
      if (c === "}") {
        if (opts.stopChar === "}") break;
        this.pos++;
        continue;
      }
      if (c === "&") {
        if (opts.stopCell) break;
        this.pos++;
        items.push({ type: "align" });
        continue;
      }
      if (c === "\\") {
        const cmd = this.peekCommand();
        if (!cmd) break;
        if (opts.stopRight && cmd.name === "right") break;
        if (opts.stopCell && (cmd.name === "end" || cmd.name === "cr" || cmd.name === "\\")) break;
        if (cmd.name === "end") break;
        if (cmd.name === "right") {
          this.pos += cmd.len;
          this.readDelimiter();
          continue;
        }
        const style = own(STYLE_SIZES, cmd.name);
        if (style !== undefined) {
          this.pos += cmd.len;
          const rest = this.parseExpression(opts);
          items.push({ type: "styleSize", display: style, body: rest });
          break;
        }
      }
      const before = this.pos;
      const node = this.parseAtomWithScripts();
      if (node.type === "row" && node.items.length === 0 && this.pos === before) {
        // Defensive: never spin on an unhandled character.
        this.pos++;
        continue;
      }
      if (node.type !== "row" || node.items.length > 0) items.push(node);
    }
    return { type: "row", items };
  }

  private parseGroup(): MathNode {
    if (this.src[this.pos] === "{") this.pos++;
    const body = this.parseExpression({ stopChar: "}" });
    if (this.src[this.pos] === "}") this.pos++;
    return body;
  }

  private parseArgument(): MathNode {
    this.skipSpace();
    if (this.pos >= this.src.length) return { type: "row", items: [] };
    if (this.src[this.pos] === "{") return this.parseGroup();
    if (this.src[this.pos] === "\\") {
      const cmd = this.peekCommand();
      if (cmd) {
        this.pos += cmd.len;
        return this.dispatchCommand(cmd.name);
      }
    }
    return this.parseAtom();
  }

  private parseAtomWithScripts(): MathNode {
    const base = this.parseAtom();
    let sub: MathNode | undefined;
    let sup: MathNode | undefined;
    let limits: boolean | undefined;
    let hasScript = false;
    for (;;) {
      this.skipSpace();
      if (this.eof) break;
      const c = this.src[this.pos];
      if (c === "^" || c === "_") {
        this.pos++;
        const arg = this.parseArgument();
        hasScript = true;
        if (c === "_") sub = arg;
        else sup = arg;
        continue;
      }
      if (c === "'") {
        let primes = "";
        while (this.src[this.pos] === "'") {
          primes += "′";
          this.pos++;
        }
        hasScript = true;
        const prime = sym(primes, "ord");
        sup = sup ? { type: "row", items: [sup, prime] } : prime;
        continue;
      }
      if (c === "\\") {
        const cmd = this.peekCommand();
        if (cmd?.name === "limits") {
          this.pos += cmd.len;
          limits = true;
          continue;
        }
        if (cmd?.name === "nolimits") {
          this.pos += cmd.len;
          limits = false;
          continue;
        }
      }
      break;
    }
    if (!hasScript) return base;
    if (base.type === "brace") {
      return { ...base, label: base.side === "over" ? sup : sub };
    }
    return { type: "scripts", base, sub, sup, limits };
  }

  private parseAtom(): MathNode {
    this.skipSpace();
    if (this.eof) return { type: "row", items: [] };
    const c = this.src[this.pos];
    if (c === "{") return this.parseGroup();
    if (c === "}") {
      this.pos++;
      return { type: "raw", text: "}" };
    }
    if (c === "&") {
      this.pos++;
      return { type: "align" };
    }
    if (c === "\\") return this.parseCommand();
    if (c === "^" || c === "_" || c === "'") {
      return { type: "row", items: [] };
    }

    const rest = this.src.slice(this.pos, this.pos + 12);
    if (rest.startsWith("...")) {
      this.pos += 3;
      return sym("…", "ord");
    }
    const multi = ["<=>", "<=", ">=", "!=", "->", "=>", "<-", "~=", ":="].find((op) => rest.startsWith(op));
    if (multi) {
      this.pos += multi.length;
      const map: Record<string, string> = {
        "<=>": "⇔",
        "<=": "≤",
        ">=": "≥",
        "!=": "≠",
        "->": "→",
        "=>": "⇒",
        "<-": "←",
        "~=": "≈",
        ":=": "≔",
      };
      return sym(map[multi], "rel");
    }

    if (c === "~") {
      this.pos++;
      return { type: "space", width: 0.25 };
    }

    const number = /^(?:\d+(?:\.\d+)?|\.\d+)/.exec(rest);
    if (number) {
      this.pos += number[0].length;
      return sym(number[0], "ord", { variant: "rm" });
    }

    const letters = /^[A-Za-z]+/.exec(rest);
    if (letters) {
      this.pos += letters[0].length;
      return sym(letters[0], "ord", { italic: true });
    }

    const cp = this.src.codePointAt(this.pos);
    if (cp === undefined) return { type: "raw", text: "" };
    const ch = String.fromCodePoint(cp);
    this.pos += ch.length;
    const info = unicodeChar(ch);
    return sym(info.text, info.kind, {
      italic: info.italic,
      variant: info.variant,
      bigop: info.bigop,
      limitsDefault: info.limitsDefault,
    });
  }

  private parseCommand(): MathNode {
    const cmd = this.peekCommand();
    if (!cmd) {
      this.pos++;
      return { type: "raw", text: "\\" };
    }
    this.pos += cmd.len;
    return this.dispatchCommand(cmd.name);
  }

  private readDelimiter(): string {
    this.skipSpace();
    if (this.eof) return "";
    const c = this.src[this.pos];
    if (c === ".") {
      this.pos++;
      return "";
    }
    if (c === "\\") {
      const cmd = this.peekCommand();
      if (!cmd) {
        this.pos++;
        return "";
      }
      this.pos += cmd.len;
      if (cmd.name === "|") return "‖";
      return own(DELIMITER_COMMANDS, cmd.name) ?? "";
    }
    this.pos++;
    if (c === "<") return "⟨";
    if (c === ">") return "⟩";
    return c;
  }

  private readTextArgument(): string {
    this.skipSpace();
    if (this.pos >= this.src.length) return "";
    if (this.src[this.pos] !== "{") {
      const c = this.src[this.pos];
      if (c === "\\") {
        const cmd = this.peekCommand();
        if (cmd) {
          this.pos += cmd.len;
          return cmd.name;
        }
      }
      this.pos++;
      return c;
    }
    this.pos++;
    let depth = 1;
    let out = "";
    while (this.pos < this.src.length) {
      const c = this.src[this.pos++];
      if (c === "\\") {
        if (this.pos >= this.src.length) break;
        const next = this.src[this.pos];
        if (next === "\\") {
          this.pos++;
          out += " ";
          continue;
        }
        if (next === "{" || next === "}" || next === "%" || next === "$" || next === "&" || next === "#" || next === "_") {
          this.pos++;
          out += next;
          continue;
        }
        if (next === "," || next === ":" || next === ">" || next === ";") {
          this.pos++;
          out += "\u2009";
          continue;
        }
        if (next === " ") {
          this.pos++;
          out += " ";
          continue;
        }
        if (/[A-Za-z]/.test(next)) {
          const cmd = this.peekCommand();
          if (cmd) {
            this.pos += cmd.len;
            if (cmd.name === "quad") out += "\u2003";
            else if (cmd.name === "qquad") out += "\u2003\u2003";
            else out += cmd.name;
            continue;
          }
        }
        this.pos++;
        out += next;
        continue;
      }
      if (c === "{") {
        depth++;
        continue;
      }
      if (c === "}") {
        depth--;
        if (depth === 0) break;
        continue;
      }
      out += c;
    }
    return out;
  }

  private readRawGroup(): string | null {
    this.skipSpace();
    if (this.src[this.pos] !== "{") return null;
    this.pos++;
    let depth = 1;
    const start = this.pos;
    while (this.pos < this.src.length) {
      const c = this.src[this.pos++];
      if (c === "\\" && this.pos < this.src.length) {
        this.pos++;
        continue;
      }
      if (c === "{") depth++;
      else if (c === "}") {
        depth--;
        if (depth === 0) return this.src.slice(start, this.pos - 1);
      }
    }
    return this.src.slice(start);
  }

  private readDimension(): number {
    const raw = this.readRawGroup() ?? "";
    const match = /^(-?\d*\.?\d+)\s*(em|ex|pt|pc|px|mu)?/.exec(raw.trim());
    if (!match) return 0.5;
    const value = Number.parseFloat(match[1]);
    const unit = match[2] ?? "em";
    const scale: Record<string, number> = { em: 1, ex: 0.5, pt: 1 / 12, pc: 1, px: 0.0625, mu: 1 / 18 };
    return Math.max(-2, Math.min(5, value * (scale[unit] ?? 1)));
  }

  private readEndCommand(): string | null {
    const cmd = this.peekCommand();
    if (!cmd || cmd.name !== "end") return null;
    this.pos += cmd.len;
    return this.readRawGroup() ?? "";
  }

  private parseEnvironment(env: string): MathNode {
    let colSpec = "";
    if (env === "array" || env === "subarray") {
      colSpec = this.readRawGroup() ?? "";
    } else if (env === "alignat" || env === "alignat*") {
      this.readRawGroup();
    }
    const rows: MathNode[][] = [];
    let current: MathNode[] = [];
    let guard = 0;
    while (this.pos < this.src.length) {
      if (++guard > 10_000) break;
      this.skipSpace();
      if (this.eof) break;
      if (this.startsWithCommand("end")) {
        const ended = this.readEndCommand();
        if (ended === env || ended === null) break;
        continue;
      }
      if (this.src[this.pos] === "}") {
        this.pos++;
        continue;
      }
      if (this.startsWithCommand("hline") || this.startsWithCommand("hdashline")) {
        const cmd = this.peekCommand();
        if (cmd) this.pos += cmd.len;
        continue;
      }
      if (this.startsWithCommand("cline")) {
        const cmd = this.peekCommand();
        if (cmd) this.pos += cmd.len;
        this.readRawGroup();
        continue;
      }
      const before = this.pos;
      const cell = this.parseExpression({ stopCell: true });
      current.push(cell);
      this.skipSpace();
      if (this.src[this.pos] === "&") {
        this.pos++;
        continue;
      }
      if (this.src.startsWith("\\\\", this.pos)) {
        this.pos += 2;
        this.skipOptionalBracket();
        rows.push(current);
        current = [];
        continue;
      }
      if (this.startsWithCommand("cr")) {
        const cmd = this.peekCommand();
        if (cmd) this.pos += cmd.len;
        rows.push(current);
        current = [];
        continue;
      }
      if (this.startsWithCommand("end")) continue;
      if (this.pos === before) this.pos++;
    }
    if (current.length && !(current.length === 1 && current[0].type === "row" && current[0].items.length === 0 && rows.length > 0)) {
      rows.push(current);
    }
    if (rows.length === 0) rows.push([{ type: "row", items: [] }]);

    const columns = Math.max(1, ...rows.map((r) => r.length));
    const matrixDelimiters = own(MATRIX_DELIMITERS, env);
    const isMatrix = matrixDelimiters !== undefined;
    const isCases = env === "cases" || env === "dcases" || env === "rcases";
    const isGather = env === "gather" || env === "gather*" || env === "equation" || env === "equation*" || env === "multline" || env === "multline*";
    let aligns: Align[];
    let mode: "matrix" | "align" | "array" | "cases";
    let delimiters: [string, string] = ["", ""];
    if (isMatrix) {
      aligns = Array.from({ length: columns }, () => "c");
      mode = "matrix";
      delimiters = matrixDelimiters ?? ["", ""];
    } else if (isCases) {
      aligns = Array.from({ length: columns }, () => "l");
      mode = "cases";
      delimiters = env === "rcases" ? ["", "}"] : ["{", ""];
    } else if (env === "array" || env === "subarray") {
      const spec = colSpec.replace(/[^lcr]/g, "");
      aligns = Array.from({ length: columns }, (_, i) => (spec[i] as Align | undefined) ?? "c");
      mode = "array";
    } else if (isGather) {
      aligns = Array.from({ length: columns }, () => "c");
      mode = "align";
    } else {
      aligns = Array.from({ length: columns }, (_, i) => (i % 2 === 0 ? "r" : "l"));
      mode = "align";
    }
    return {
      type: "grid",
      rows,
      aligns,
      mode,
      delimiters,
      small: env === "smallmatrix" || env === "subarray",
    };
  }

  private dispatchCommand(name: string): MathNode {
    // TeX spacing commands.
    const space = own(SPACES, name);
    if (space !== undefined) return { type: "space", width: space };
    if (name === "hspace" || name === "hspace*") return { type: "space", width: this.readDimension() };
    if (name === "limits" || name === "nolimits" || name === "nonumber" || name === "notag") {
      return { type: "row", items: [] };
    }
    if (name === "\\" || name === "cr") return { type: "break" };
    if (name === "displaystyle" || name === "textstyle" || name === "scriptstyle" || name === "scriptscriptstyle") {
      const display = name === "displaystyle";
      const body = this.parseArgument();
      return { type: "styleSize", display, body, small: name === "scriptstyle" || name === "scriptscriptstyle" };
    }
    if (name === "{" || name === "}" || name === "%" || name === "$" || name === "&" || name === "#" || name === "_") {
      return sym(name, name === "{" ? "open" : name === "}" ? "close" : "ord");
    }
    if (name === "|") return sym("‖", "ord");

    // \begin{env} ... \end{env}
    if (name === "begin") {
      const env = this.readRawGroup();
      if (!env) return { type: "raw", text: "\\begin" };
      return this.parseEnvironment(env);
    }
    if (name === "end") {
      this.readRawGroup();
      return { type: "row", items: [] };
    }

    // \left ... \right
    if (name === "left") {
      const open = this.readDelimiter();
      const body = this.parseExpression({ stopRight: true });
      let close = "";
      if (this.startsWithCommand("right")) {
        const cmd = this.peekCommand();
        if (cmd) this.pos += cmd.len;
        close = this.readDelimiter();
      }
      return { type: "delim", open, close, body };
    }
    if (name === "middle") {
      const glyph = this.readDelimiter();
      return sym(glyph, "ord", { size: 2 });
    }
    if (name === "big" || name === "Big" || name === "bigg" || name === "Bigg" || name === "bigl" || name === "bigr" || name === "Bigl" || name === "Bigr" || name === "biggl" || name === "biggr" || name === "Biggl" || name === "Biggr" || name === "bigm" || name === "Bigm") {
      const glyph = this.readDelimiter();
      const size =
        name.startsWith("Bigg") ? 4 : name.startsWith("bigg") ? 3 : name.startsWith("Big") ? 2 : 1;
      const kind: AtomKind = name.endsWith("l") ? "open" : name.endsWith("r") ? "close" : "ord";
      return sym(glyph, kind, { size });
    }

    // Fractions and binomials.
    if (name === "frac" || name === "dfrac" || name === "tfrac" || name === "cfrac") {
      const num = this.parseArgument();
      const den = this.parseArgument();
      const display = name === "dfrac" || name === "cfrac" ? true : name === "tfrac" ? false : undefined;
      return { type: "frac", num, den, display };
    }
    if (name === "binom" || name === "dbinom" || name === "tbinom") {
      const top = this.parseArgument();
      const bottom = this.parseArgument();
      return { type: "binom", top, bottom };
    }

    // Roots.
    if (name === "sqrt") {
      this.skipSpace();
      let index: MathNode | undefined;
      if (this.src[this.pos] === "[") {
        this.pos++;
        index = this.parseExpression({ stopChar: "]" });
        if (this.src[this.pos] === "]") this.pos++;
      }
      const body = this.parseArgument();
      return { type: "sqrt", body, index };
    }

    // Over/under constructions.
    if (name === "overset" || name === "stackrel") {
      const over = this.parseArgument();
      const base = this.parseArgument();
      return { type: "limits", base, over };
    }
    if (name === "underset") {
      const under = this.parseArgument();
      const base = this.parseArgument();
      return { type: "limits", base, under };
    }
    if (name === "substack") {
      const body = this.parseGroup();
      return { type: "styleSize", display: false, body, small: true };
    }

    // Fonts and text.
    const variant = own(VARIANTS, name);
    if (variant !== undefined) {
      return { type: "style", variant, body: this.parseArgument() };
    }
    if (Object.hasOwn(TEXT_VARIANTS, name)) {
      const text = this.readTextArgument();
      return { type: "text", text, variant: TEXT_VARIANTS[name] };
    }
    if (name === "operatorname") {
      let limitsDefault = false;
      if (this.src[this.pos] === "*") {
        this.pos++;
        limitsDefault = true;
      }
      const text = this.readTextArgument();
      return sym(text.trim() || "op", "op", { variant: "rm", func: true, limitsDefault });
    }
    if (name === "pmod") {
      const body = this.parseArgument();
      return {
        type: "row",
        items: [
          { type: "space", width: 0.4 },
          sym("(", "open"),
          sym("mod", "op", { variant: "rm", func: true }),
          { type: "space", width: 0.1667 },
          body,
          sym(")", "close"),
        ],
      };
    }
    if (name === "mod") return sym("mod", "op", { variant: "rm", func: true });
    if (name === "bmod") return sym("mod", "bin", { variant: "rm" });

    const named = own(NAMED_OPERATORS, name);
    if (named !== undefined) {
      const label = name === "argmax" ? "arg max" : name === "argmin" ? "arg min" : name;
      return sym(label, "op", { variant: "rm", func: true, limitsDefault: named });
    }

    const big = own(BIG_OPERATORS, name);
    if (big !== undefined) {
      return sym(big[0], "op", { bigop: true, limitsDefault: big[1], italic: false });
    }

    // Accents and lines.
    const accent = own(ACCENTS, name);
    if (accent !== undefined) {
      return { type: "accent", mark: accent[0], body: this.parseArgument(), wide: accent[1] };
    }
    if (name === "overline") return { type: "line", side: "over", body: this.parseArgument() };
    if (name === "underline") return { type: "line", side: "under", body: this.parseArgument() };
    if (name === "overbrace" || name === "underbrace") {
      const side = name === "overbrace" ? "over" : "under";
      return { type: "brace", side, body: this.parseArgument() };
    }

    // Grammatical helpers.
    if (name === "phantom" || name === "hphantom" || name === "vphantom") {
      return { type: "phantom", body: this.parseArgument() };
    }
    if (name === "boxed" || name === "fbox") {
      return { type: "boxed", body: this.parseArgument() };
    }
    if (name === "cancel" || name === "bcancel" || name === "xcancel") {
      const style = name === "cancel" ? "" : name === "bcancel" ? "back" : "cross";
      return { type: "cancel", body: this.parseArgument(), style };
    }
    if (name === "not") {
      const next = this.parseArgument();
      if (next.type === "sym" && next.text) {
        const negated = own(NEGATED, next.text);
        return sym(negated ?? `${next.text}\u0338`, next.kind, { italic: next.italic, variant: next.variant });
      }
      return next;
    }
    if (name === "textcolor" || name === "colorbox" || name === "color") {
      const color = (this.readRawGroup() ?? "").trim();
      const safe = /^#[0-9a-fA-F]{3,8}$/.test(color) || /^[a-zA-Z]+$/.test(color) ? color : null;
      if (name === "colorbox") {
        const body = this.parseArgument();
        return body;
      }
      const body = this.parseArgument();
      return safe ? { type: "color", color: safe, body } : body;
    }
    if (name === "tag" || name === "label") {
      this.readTextArgument();
      return { type: "row", items: [] };
    }

    const letter = own(LETTER_SYMBOLS, name);
    if (letter !== undefined) {
      return sym(letter[0], "ord", { italic: letter[1] });
    }
    const binary = own(BINARY_SYMBOLS, name);
    if (binary !== undefined) return sym(binary, "bin");
    const relation = own(RELATION_SYMBOLS, name);
    if (relation !== undefined) return sym(relation, "rel");
    const ordinary = own(ORDINARY_SYMBOLS, name);
    if (ordinary !== undefined) {
      const delim = own(DELIMITER_COMMANDS, name);
      const kind: AtomKind =
        delim && (name === "lvert" || name === "lVert" || name === "lbrace" || name === "lparen" || name === "lbrack" || name === "langle" || name === "lfloor" || name === "lceil")
          ? "open"
          : delim && (name === "rvert" || name === "rVert" || name === "rbrace" || name === "rparen" || name === "rbrack" || name === "rangle" || name === "rfloor" || name === "rceil")
            ? "close"
            : "ord";
      return sym(ordinary, kind);
    }

    return { type: "raw", text: `\\${name}` };
  }
}

/** Parses TeX math into a forgiving tree. Never throws on malformed input. */
export function parseTex(source: string): MathNode {
  try {
    return new Parser(source).parse();
  } catch {
    return { type: "raw", text: source };
  }
}
