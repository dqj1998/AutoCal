// Telegram retains allowed_updates when a later poller omits it. [] restores
// the normal default subscription, including callback_query, without an ACK.
export async function restoreDefaultUpdates(telegram, { originalStopped, testStopped }) {
  if (!originalStopped || !testStopped) throw new Error("pollers must both be stopped");
  const updates = await telegram("getUpdates", { timeout: 0, limit: 1, allowed_updates: [] });
  if (!Array.isArray(updates)) throw new Error("invalid filter-restoration response");
  return { allowed_updates: [], offset_sent: false, updates_acknowledged: 0, returned_unacknowledged: updates.length };
}
