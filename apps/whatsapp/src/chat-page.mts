// Functions that run inside the provider's WhatsApp Web page. Puppeteer
// serializes each one, so each must stay self-contained: no imports, no
// module-level helpers and no outer variables.

type PageModules = { require(name: string): any };

/**
 * Sends the read receipt for exactly these messages of one chat. The library's own `sendSeen` marks the whole chat, also
 * messages Core did not take. In a group WhatsApp sends receipts whatever the
 * account's privacy setting says; in a direct chat the page's rule applies.
 */
export async function browserMarkRead({ chatId, messageIds }: { chatId: string; messageIds: string[] }): Promise<void> {
  const page = globalThis as unknown as PageModules;
  const chat = page.require('WAWebWidFactory').createWid(chatId);
  const messageKey = page.require('WAWebMsgKey');
  const senders = new Map<string, { sender: any; ids: string[] }>();
  for (const messageId of messageIds) {
    const key = (messageKey.default ?? messageKey).fromString(messageId);
    const sender = key.participant ?? key.remote;
    const entry = senders.get(String(sender)) ?? { sender, ids: [] };
    entry.ids.push(key.id);
    senders.set(String(sender), entry);
  }
  await page.require('WAWebSendReceiptJobCommon').sendAggregateReceipts({
    to: chat,
    type: page.require('WAWebSendReadReceiptJob').getReadReceiptType(chat),
    t: Date.now().toString(),
    groupedReceipt: new Map([...senders.values()].map(({ sender, ids }) => [sender, ids])),
  });
}

/** Shows or clears "typing…". WhatsApp forwards it only while the account is available. */
export async function browserTyping({ chatId, active }: { chatId: string; active: boolean }): Promise<void> {
  const page = globalThis as unknown as PageModules;
  const chat = page.require('WAWebWidFactory').createWid(chatId);
  const state = page.require('WAWebChatStateBridge');
  if (!active) return state.sendChatStatePaused(chat);
  await page.require('WAWebPresenceChatAction').sendPresenceAvailable();
  await state.sendChatStateComposing(chat);
}
