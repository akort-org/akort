export const GITHUB_URL = "https://github.com/akort-org/akort";
export const DESIGN_GITHUB_URL = "https://github.com/akort-org/akort-design";

export const SHOWCASE_SLUGS = [
  "agent-tree",
  "plan",
  "inline-chat",
  "prs",
  "routing",
  "connect",
] as const;
export type ShowcaseSlug = (typeof SHOWCASE_SLUGS)[number];
