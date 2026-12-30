import type { TranslationKey } from "../../i18n/types";

/** `RiskTier` as serialized by mur-common (kebab-case). */
const RISK_KEY: Record<string, TranslationKey> = {
  read: "risk.read",
  write: "risk.write",
  "network-egress": "risk.networkEgress",
  spend: "risk.spend",
  destructive: "risk.destructive",
  privileged: "risk.privileged",
};

/** The tiers whose approval cannot be taken back afterwards. */
const HIGH_RISK = new Set(["destructive", "privileged"]);

export const isHighRisk = (risk: string): boolean => HIGH_RISK.has(risk);

/** A tier this build does not know is shown as sent, never hidden. */
export const riskLabel = (risk: string, t: (k: TranslationKey) => string): string =>
  RISK_KEY[risk] ? t(RISK_KEY[risk]) : risk;
