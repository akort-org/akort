// Colours for the code blocks: one ordered list of patterns per language, no state apart from what comes before a
// word. The same text always gives the same tokens, and the tokens joined are the text, so server and browser agree.

export type TokenType = "comment" | "string" | "keyword" | "command" | "attribute" | "reference" | "number";

/** A plain string is text without a colour. */
export type Token = string | { readonly type: TokenType; readonly text: string };

type Rule = readonly [type: TokenType | "plain", pattern: RegExp];

const AKD_KEYWORDS = new Set(
  (
    "design use as preservation tokens theme theme-override styles code-connect internal-components " +
    "page section artboard frame group component component-set instance slot override prop prop-ref bind mode style " +
    "rect rounded-rect ellipse line polygon star vector boolean text text-path span icon image slice vertex " +
    "fill stroke mask effect shadow inner-shadow blur backdrop-blur noise texture glass effect-exotic " +
    "width-point dynamic-stroke stroke-seed layout-guide ruler export " +
    "color space radius number string bool"
  ).split(" "),
);

const COMMANDS = new Set(
  (
    "check build compile import sync-back extract tokens fmt lint render export inspect-at diff watch icons docs mcp " +
    "parity vcs help"
  ).split(" "),
);

const NUMBER = /-?\d+(?:\.\d+)?(?:e-?\d+)?(?:px|fr|%)?(?![\w.])/y;
const STRING = /"(?:\\.|[^"\\\n])*"/y;

const AKD: readonly Rule[] = [
  ["comment", /\/\/.*|\/\*[\s\S]*?\*\//y],
  ["string", STRING],
  ["number", /#[0-9a-fA-F]{3,8}(?!\w)/y],
  ["reference", /[$@][A-Za-z_][\w-]*(?:\.[\w-]+)*/y],
  // `w=` as well as the aligned `ink   = ` in a tokens block
  ["attribute", /[A-Za-z_][\w-]*(?:\.[\w-]+)*(?=[ \t]*=)/y],
  ["number", /(?:true|false)(?![\w-])/y],
  ["number", NUMBER],
  ["keyword", /[A-Za-z_][\w-]*/y],
  ["plain", /[\w.]+|[\s\S]/y],
];

const TOML: readonly Rule[] = [
  ["comment", /#.*/y],
  ["keyword", /\[\[?[\w.-]+\]\]?(?=[ \t]*(?:\n|$|#))/y],
  ["attribute", /[\w.-]+(?=[ \t]*=)/y],
  ["string", STRING],
  ["number", /(?:true|false)(?![\w-])/y],
  ["number", NUMBER],
  ["plain", /[\w.-]+|[\s\S]/y],
];

const JSON_RULES: readonly Rule[] = [
  ["attribute", /"(?:\\.|[^"\\\n])*"(?=\s*:)/y],
  ["string", STRING],
  ["number", /(?:true|false|null)(?!\w)/y],
  ["number", NUMBER],
  ["plain", /\w+|[\s\S]/y],
];

const SHELL: readonly Rule[] = [
  ["string", /"(?:\\.|[^"\\])*"|'[^']*'/y],
  ["comment", /#.*/y],
  ["attribute", /--?[A-Za-z][\w-]*/y],
  ["command", /[^\s"'|;&#=]+/y],
  ["plain", /[\s\S]/y],
];

const LANGUAGES: Readonly<Record<string, readonly Rule[]>> = {
  akd: AKD,
  "akd-fragment": AKD,
  toml: TOML,
  json: JSON_RULES,
  sh: SHELL,
  bash: SHELL,
};

/** The first rule that matches at `start`. Every list ends with a rule for any character. */
function matchAt(rules: readonly Rule[], text: string, start: number): { type: Rule[0]; value: string } {
  for (const [type, pattern] of rules) {
    pattern.lastIndex = start;
    const value = pattern.exec(text)?.[0];
    if (value) return { type, value };
  }
  throw new Error(`No rule matches at ${start}`);
}

/** Decides what a shell word is: only the program and the first akort-design command get a colour. */
function shellWords() {
  let expectProgram = true;
  let expectCommand = false;
  return (type: Rule[0], value: string, before: string): Rule[0] => {
    if (value === "\n" && before !== "\\") {
      expectProgram = true;
      expectCommand = false;
    } else if (value === "|" || value === ";" || value === "&") {
      expectProgram = true;
    }
    const startsWord = before === "" || /[\s(|;&]/.test(before);
    if (type === "comment" || type === "attribute") return startsWord ? type : "plain";
    if (type !== "command") return type;
    if (expectProgram && startsWord) {
      expectProgram = false;
      expectCommand = value === "akort-design";
      return "command";
    }
    if (expectCommand && startsWord && COMMANDS.has(value)) {
      // `vcs merge` is one command of two words.
      expectCommand = value === "vcs";
      return "command";
    }
    if (expectCommand && startsWord && /^(?:textconv|merge|recover|install-git-drivers)$/.test(value)) {
      expectCommand = false;
      return "command";
    }
    return "plain";
  };
}

/** In `w=fill`, `row|column` or `[text, fill]` the word is a value, not the keyword of the same name. */
function akdWord(type: Rule[0], value: string, before: string, lead: string): Rule[0] {
  if (type === "keyword") return AKD_KEYWORDS.has(value) && !/[\w.-]/.test(before) && !/[=|,[(]/.test(lead) ? type : "plain";
  if (type === "attribute" || type === "number") return /[\w.]/.test(before) ? "plain" : type;
  return type;
}

export function highlight(language: string, text: string): readonly Token[] {
  const rules = LANGUAGES[language];
  if (!rules) return [text];
  const classify = rules === SHELL ? shellWords() : rules === AKD ? akdWord : (type: Rule[0]) => type;

  const tokens: Token[] = [];
  let plain = "";
  let position = 0;
  // The last character that is not a space.
  let lead = "";
  while (position < text.length) {
    const match = matchAt(rules, text, position);
    const type = classify(match.type, match.value, text.charAt(position - 1), lead);
    // A refused comment or flag starts with an ordinary character; what follows it is read anew.
    const value = type === "plain" && match.type === "comment" ? match.value.charAt(0) : match.value;
    if (type === "plain") {
      plain += value;
    } else {
      if (plain) tokens.push(plain);
      plain = "";
      tokens.push({ type, text: value });
    }
    if (/[^ \t]/.test(value)) lead = value.charAt(value.length - 1);
    position += value.length;
  }
  if (plain) tokens.push(plain);
  return tokens;
}
