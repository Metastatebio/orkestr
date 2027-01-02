// Functions that run inside the provider's WhatsApp Web page. Puppeteer
// serializes each one, so each must stay self-contained: no imports, no
// module-level helpers and no outer variables.

type PageModules = { require(name: string): any; Debug?: { VERSION?: unknown } };

/** The page result of `browserGroupCreate`. `stage: prepared` proves nothing was sent to WhatsApp. */
export type GroupCreatePageResult =
  | { ok: true; gid: string; protocol: Record<string, unknown> }
  | { ok: false; stage: 'prepared' | 'external_create'; code: string; protocol: Record<string, unknown>; diagnostic?: unknown };

/**
 * Creates one group with the page's own group job. Every step before the job
 * call is the `prepared` stage: loading the job bundle, checking the protocol
 * and resolving each participant. The creator joins automatically and is
 * skipped in `participantIds`. The result carries the group ID before any
 * further setup, so setup can never turn into a second create.
 */
export async function browserGroupCreate({ title, participantIds }: { title: string; participantIds: string[] }):
  Promise<GroupCreatePageResult> {
  const page = globalThis as unknown as PageModules;
  const serialized = (wid: any): string => typeof wid === 'string' ? wid
    : wid?._serialized || wid?.$1 || (wid?.user && wid?.server ? `${wid.user}@${wid.server}` : '');
  const diagnose = (error: any) => {
    const names = ['Error', 'TypeError', 'ReferenceError', 'ServerStatusCodeError', 'GroupAlreadyExistsError'];
    const message = String(error?.message || '');
    const missing = message.match(/Cannot read properties of (?:undefined|null) \(reading '([A-Za-z_$]{1,48})'\)/);
    return {
      name: names.includes(error?.name) ? error.name : 'Error',
      reason: missing ? `missing_property_${missing[1]}` : /is not a function/.test(message) ? 'missing_function' : 'upstream_error',
      status: Number.isInteger(error?.statusCode) ? error.statusCode : Number.isInteger(error?.status) ? error.status : null,
    };
  };
  let stage: 'prepared' | 'external_create' = 'prepared';
  let protocol: Record<string, unknown> = { adapter: 'group_create_v1', available: false };
  try {
    const groupJob = () => { try { return page.require('WAWebGroupCreateJob'); } catch { return null; } };
    let job = groupJob();
    // Newer Web builds keep group creation in the New Group lazy bundle.
    // Loading it is not a create and finishes before external dispatch.
    let loader: any;
    try { loader = page.require('WAWebNewGroupFlowLoadable'); } catch { /* Older build. */ }
    const canLoad = typeof loader?.requireBundle === 'function';
    if (typeof job?.createGroup !== 'function' && canLoad) {
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        await Promise.race([
          loader.requireBundle(),
          new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('group_bundle_timeout')), 10000); }),
        ]);
      } finally { clearTimeout(timer); }
      job = groupJob();
    }
    const factory = page.require('WAWebWidFactory');
    const query = page.require('WAWebQueryExistsJob');
    const me = page.require('WAWebUserPrefsMeUser');
    const version = page.Debug?.VERSION;
    protocol = {
      ...protocol,
      available: typeof job?.createGroup === 'function' && typeof factory?.createWid === 'function' &&
        typeof query?.queryWidExists === 'function' && typeof me?.getMaybeMePnUser === 'function',
      version: typeof version === 'string' && /^\d+(?:\.\d+){1,5}$/.test(version) ? version : '',
      // Protocol shape only: no page source, identities or session material.
      createArity: typeof job?.createGroup === 'function' ? job.createGroup.length : null,
      bundleLoadable: canLoad,
    };
    if (!protocol.available) return { ok: false, stage, code: 'whatsapp_group_protocol_unavailable', protocol };
    const selfIds = new Set([serialized(me.getMaybeMePnUser()), serialized(me.getMaybeMeLidUser?.())].filter(Boolean));
    if (!selfIds.size) return { ok: false, stage, code: 'whatsapp_group_self_identity_unavailable', protocol };
    const participants: { phoneNumber: unknown }[] = [];
    const seen = new Set<string>();
    for (const id of participantIds) {
      if (selfIds.has(id)) continue;
      const result = await query.queryWidExists(factory.createWid(id));
      const wid = result?.wid;
      const resolved = serialized(wid);
      if (!resolved) return { ok: false, stage, code: 'whatsapp_group_participant_unresolved', protocol };
      if (selfIds.has(resolved) || seen.has(resolved)) continue;
      seen.add(resolved);
      participants.push({ phoneNumber: wid });
    }
    // Resolved WIDs let WhatsApp choose the addressing mode.
    stage = 'external_create';
    const result = await job.createGroup({
      title, ephemeralDuration: 0, announce: true, restrict: false,
      membershipApprovalMode: false, memberAddMode: false,
    }, participants);
    const gid = serialized(result?.wid || result?.gid);
    if (!/^[A-Za-z0-9._-]{1,180}@g\.us$/i.test(gid)) {
      return { ok: false, stage, code: 'whatsapp_group_id_unrecognized', protocol };
    }
    return { ok: true, gid, protocol };
  } catch (error) {
    return { ok: false, stage, code: 'whatsapp_group_protocol_error', protocol, diagnostic: diagnose(error) };
  }
}

/**
 * Maps group owner IDs to phone-number WIDs, as the provider library does for
 * participants. The account's own LID maps to its own phone-number WID. An ID
 * without a mapping is returned unchanged.
 */
export function browserPhoneNumberIds(ids: string[]): string[] {
  const page = globalThis as unknown as PageModules;
  const me = page.require('WAWebUserPrefsMeUser');
  const pn = me.getMaybeMePnUser?.()?._serialized;
  const lid = me.getMaybeMeLidUser?.()?._serialized;
  const { toPn } = page.require('WAWebLidMigrationUtils');
  const factory = page.require('WAWebWidFactory');
  return ids.map(id => {
    if (lid && pn && id === lid) return pn;
    try {
      return toPn(factory.createWid(id))?._serialized ?? id;
    } catch {
      return id;
    }
  });
}

/** Asks WhatsApp to end this device's link. */
export async function browserLogout(): Promise<void> {
  await (globalThis as unknown as PageModules).require('WAWebSocketModel').Socket.logout();
}

/** Whether the page can draw an image, checked before anything is sent to WhatsApp. */
export async function browserImageDraws(source: string): Promise<boolean> {
  const image = new (globalThis as unknown as { Image: new () => { src: string; decode(): Promise<void> } }).Image();
  image.src = source;
  return image.decode().then(() => true, () => false);
}
