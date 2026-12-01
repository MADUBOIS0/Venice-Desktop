// Alertes de solde bas et de budget mensuel dépassé (une fois par seuil et par session).
import { api } from "./api";
import { refreshPlan } from "./plan";
import { aggregate, fmtCost } from "./usage";
import { state } from "./state";
import { toast } from "./ui";
import { locale, t } from "./i18n";

const warned = new Set<string>();

function warnOnce(key: string, msg: string) {
  if (warned.has(key)) return;
  warned.add(key);
  toast(msg, true);
}

/** Vérifie le budget du mois (estimation locale) et, au plus toutes les 10 min, le forfait et le solde. */
export async function checkBudget(force = false) {
  const s = state.settings;
  if (!s) return;
  if (s.monthlyBudget) {
    const log = await api.getUsage().catch(() => ({}));
    const spent = aggregate(log, new Date().getDate(), s).total;
    if (spent >= s.monthlyBudget) {
      warnOnce("budget-100", `${t("budgetExceeded")} ${fmtCost(spent)} ${t("contextOver")} ${s.monthlyBudget} $ ${t("budgetEstimate")}`);
    } else if (spent >= s.monthlyBudget * 0.8) {
      warnOnce("budget-80", `${t("budget80")} ${fmtCost(spent)} ${t("contextOver")} ${s.monthlyBudget} $ ${t("budgetEstimate")}`);
    }
  }
  // Forfait relu au plus toutes les 10 minutes : jauge de la barre latérale et alerte de solde.
  const p = await refreshPlan(force);
  if (s.balanceAlert == null || !p || (p.usd == null && p.bundled == null)) return;
  const spendable = (p.usd ?? 0) + (p.bundled ?? 0);
  if (spendable < s.balanceAlert) {
    warnOnce("balance", `${t("lowBalance")} ${spendable.toLocaleString(locale(), { maximumFractionDigits: 2 })} $ ${t("alertUnder")} ${s.balanceAlert} $).`);
  } else {
    warned.delete("balance");
  }
}
