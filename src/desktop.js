// Projects the Teams page's own IndexedDB cache; raw records never leave the page.
// Evaluated with JSON params and the fixed account-cache selector.
async (p, select) => {
  const cache = select(await indexedDB.databases());
  if (cache.error) return { error: cache.error };
  const req = q => new Promise((resolve, reject) => {
    q.onsuccess = () => resolve(q.result);
    q.onerror = () => reject(q.error);
  });
  const openName = name => {
    // If the cache disappeared after enumeration, abort rather than create a database.
    const q = indexedDB.open(name);
    q.onupgradeneeded = () => q.transaction.abort();
    return req(q);
  };
  const open = k => {
    if (!cache[k]) throw Error('layout');
    return openName(cache[k]);
  };
  // Missing cache timestamps can be -1. Keep sort keys valid for CLI cursors.
  const time = t => Number.isFinite(+t) && +t > 0 && +t <= 8640000000000000 ? Math.trunc(+t) : 0;
  const iso = t => time(t) ? new Date(time(t)).toISOString() : null;
  // Work identities match Graph's object IDs. Personal/Skype MRIs keep their namespace.
  const uid = m => typeof m === 'string' ? m.replace(/^.*\//, '').replace(/^8:orgid:/, '') : '';
  const system = t => /^(ThreadActivity|Event|Control)\//.test(t || '');
  const quoted = m => {
    const metadata = ((m.computed && m.computed.quotedMessages) || m.quotedMessages || [])[0];
    if (metadata && typeof metadata.messageId === 'string') return metadata.messageId;
    const tag = String(m.content || '').match(/<blockquote\b[^>]*>/i)?.[0] || '';
    if (!/\bitemtype=["']http:\/\/schema.skype.com\/Reply["']/i.test(tag)) return null;
    return tag.match(/\bitemid=["']([^"']+)["']/i)?.[1] || null;
  };
  const page = rows => {
    rows.sort((a, b) => b.t - a.t || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
    const c = p.after;
    if (c) rows = rows.filter(r => r.t < c.t || r.t == c.t && r.id > c.id);
    const items = rows.slice(0, p.limit), last = items[items.length - 1];
    return { items, next: rows.length > p.limit ? { t: last.t, id: last.id } : null };
  };
  const profiles = async ids => {
    const names = new Map();
    // The personal cache account key is an object ID, not the user's messaging MRI.
    let me = p.personal ? null : cache.account, db;
    try {
      db = await open('profiles');
      const store = db.transaction('profiles').objectStore('profiles');
      const own = new Promise((resolve, reject) => {
        let found = null;
        const q = store.openCursor();
        q.onerror = () => reject(q.error);
        q.onsuccess = () => {
          const cursor = q.result;
          if (!cursor) return resolve(found === null ? me : found);
          const record = cursor.value;
          const id = record && uid(record.mri);
          if (id && record.objectId === cache.account) {
            // Conflicting aliases must not arbitrarily identify the viewer.
            if (found !== null && found !== id) return resolve(null);
            found = id;
          }
          cursor.continue();
        };
      });
      // Queue lookups before awaiting so the readonly transaction remains active.
      const lookups = ids.map(async id => {
        const record = await req(store.get(id.startsWith('8:') ? id : '8:orgid:' + id));
        if (record && typeof record.displayName === 'string' && record.displayName) names.set(id, record.displayName);
      });
      [me] = await Promise.all([own, Promise.all(lookups)]);
    } catch (_) {
      // Profiles are optional. Missing names or viewer identity must not hide chats.
    } finally {
      if (db) db.close();
    }
    return { names, me };
  };
  // Teams can split reply chains across several stores (replychains, replychains-2, ...).
  // Numeric order keeps the primary store's copy of a message found in more than one.
  const chain = async (db, id) => {
    const rank = n => +(n.split('-')[1] || 1);
    const names = [...db.objectStoreNames].filter(n => /^replychains(-\d+)?$/.test(n)).sort((a, b) => rank(a) - rank(b));
    if (!names.length) throw Error('layout');
    const tx = db.transaction(names);
    const lists = await Promise.all(names.map(n => req(tx.objectStore(n).getAll(IDBKeyRange.bound([id], [id, []])))));
    return lists.flat().flatMap(rc => Object.values((rc && rc.messageMap) || {}));
  };
  const rank = n => +(n.split('-')[1] || 1);
  const boundedRecords = (store, limit, range) => new Promise((resolve, reject) => {
    const rows = [];
    const q = range ? store.openCursor(range) : store.openCursor();
    q.onerror = () => reject(q.error);
    q.onsuccess = () => {
      const cursor = q.result;
      if (!cursor) return resolve({ rows, partial: false });
      if (rows.length >= limit) return resolve({ rows, partial: true });
      rows.push(cursor.value);
      cursor.continue();
    };
  });
  const plain = value => {
    const entities = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: ' ' };
    return String(value || '').slice(0, 16384)
      .replace(/<(?:br|\/p|\/div|\/li)\b[^>]*>/gi, ' ')
      .replace(/<[^>]*>/g, ' ')
      .replace(/&(#x[0-9a-f]+|#\d+|amp|lt|gt|quot|apos|nbsp);/gi, (m, entity) => {
        if (entity[0] !== '#') return entities[entity.toLowerCase()] || ' ';
        const n = Number.parseInt(entity.slice(1).replace(/^x/i, ''), /^#x/i.test(entity) ? 16 : 10);
        return Number.isFinite(n) && n > 0 && n <= 0x10ffff ? String.fromCodePoint(n) : ' ';
      }).split(/\s+/).join(' ').trim();
  };
  const globalSearch = async (conversationRows, enumerationPartial) => {
    const conversations = conversationRows.filter(c => c && typeof c.id === 'string')
      .filter(c => c.type == 'Chat' || c.type == 'Meeting' || c.type == 'StreamOfNotes')
      .sort((a, b) => time(b.lastMessageTimeUtc) - time(a.lastMessageTimeUtc));
    const byId = new Map(conversations.map(c => [c.id, c]));
    const needle = p.searchQuery.toLocaleLowerCase();
    const rows = [], seen = new Set(), state = { scanned: 0, partial: false };
    const scanDb = async (db, chat) => {
      const names = [...db.objectStoreNames].filter(n => /^replychains(-\d+)?$/.test(n))
        .sort((a, b) => rank(a) - rank(b));
      if (!names.length) throw Error('layout');
      if (names.length > 8) {
        names.length = 8;
        state.partial = true;
      }
      for (const name of names) {
        const found = await boundedRecords(
          db.transaction(name).objectStore(name), 1000, IDBKeyRange.bound([chat], [chat, []]));
        if (found.partial) state.partial = true;
        for (const rc of found.rows) {
          const messages = Object.values((rc && rc.messageMap) || {});
          for (const m of messages) {
            if (state.scanned >= 20000 || state.partial) {
              state.partial = true;
              return;
            }
            state.scanned++;
            if (!m || typeof m.id !== 'string' || system(m.messageType) || m.deletionInfo) continue;
            const key = chat + '\0' + m.id;
            if (seen.has(key)) continue;
            seen.add(key);
            const text = plain(m.content);
            const at = text.toLocaleLowerCase().indexOf(needle);
            if (at < 0) continue;
            const start = Math.max(0, at - 120);
            const end = Math.min(text.length, at + 380);
            rows.push({ t: time(m.originalArrivalTime), id: m.id, chat, value: {
              id: m.id, chatId: chat, createdDateTime: iso(m.originalArrivalTime),
              sender: typeof m.imDisplayName === 'string' ? m.imDisplayName : null,
              senderId: uid(m.creator),
              _senderId: uid(m.creator),
              snippet: (start > 0 ? '…' : '') + text.slice(start, end) + (end < text.length ? '…' : ''),
            } });
          }
        }
      }
    };
    const current = await open('replies');
    try {
      for (const conversation of conversations) {
        await scanDb(current, conversation.id);
        if (state.partial) break;
        for (const name of (cache.older || []).slice(0, 4)) {
          let db;
          try {
            db = await openName(name);
            await scanDb(db, conversation.id);
          } catch (_) {
            // Older caches are optional; current-cache results remain available.
          } finally {
            if (db) db.close();
          }
          if (state.partial) break;
        }
        if (state.partial) break;
      }
    } finally { current.close(); }
    if ((cache.older || []).length > 4) state.partial = true;
    rows.sort((a, b) => b.t - a.t || (a.chat < b.chat ? -1 : a.chat > b.chat ? 1 : a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
    const selected = rows.slice(p.offset, p.offset + p.limit);
    const partial = enumerationPartial || state.partial;
    const items = selected.map(row => {
      const c = byId.get(row.chat);
      const one = /@unq\.gbl\.spaces$/.test(c.id);
      return { ...row.value, chat: {
        id: c.id, topic: (c.threadProperties || {}).topic || null,
        chatType: c.type == 'Meeting' ? 'meeting' : one || c.type == 'StreamOfNotes' ? 'oneOnOne' : 'group',
        lastUpdatedDateTime: iso(c.lastMessageTimeUtc),
        members: [...new Set((c.members || []).map(m => uid(m.id)))].filter(Boolean)
          .map(id => ({ userId: id, displayName: null })),
      } };
    });
    const ids = [...new Set(items.flatMap(item => [...item.chat.members.map(m => m.userId), item._senderId]))].filter(Boolean);
    const { names, me } = await profiles(ids);
    for (const item of items) {
      for (const member of item.chat.members) member.displayName = names.get(member.userId) || null;
      item.sender = item.sender || names.get(item._senderId) || null;
      delete item._senderId;
    }
    return { me, items, nextOffset: !partial && rows.length > p.offset + items.length ? p.offset + items.length : null,
      partial: partial ? { reason: 'desktop_scan_limit' } : null };
  };

  const cdb = await open('conversation');
  let pg, search;
  try {
    const store = cdb.transaction('conversations').objectStore('conversations');
    if (p.query == 'chats') {
      pg = page((await req(store.getAll()))
        .filter(c => c.type == 'Chat' || c.type == 'Meeting' || c.type == 'StreamOfNotes')
        .map(c => ({ t: time(c.lastMessageTimeUtc), id: c.id, c })));
    } else if (p.query == 'search') {
      search = await boundedRecords(store, 500);
    } else if (!await req(store.get(p.chat))) return { error: 'not_found' };
  } finally { cdb.close(); }
  if (search) return globalSearch(search.rows, search.partial);
  const rdb = await open('replies');
  try {
    if (pg) {
      const chats = pg.items.map(({ c }) => {
        const lm = c.lastMessage || {}, one = /@unq\.gbl\.spaces$/.test(c.id), names = new Map();
        const horizon = +((c.properties || {}).consumptionhorizon || '').split(';')[0];
        const members = new Set((c.members || []).map(m => uid(m.id))
          .concat(one ? c.id.slice(3).split('@')[0].split('_') : []));
        if (lm.imdisplayname) names.set(uid(lm.from), lm.imdisplayname);
        return { c, one, members, names, value: {
          id: c.id, topic: (c.threadProperties || {}).topic || null,
          chatType: c.type == 'Meeting' ? 'meeting' : one || c.type == 'StreamOfNotes' ? 'oneOnOne' : 'group',
          lastUpdatedDateTime: iso(c.lastMessageTimeUtc),
          viewpoint: { lastMessageReadDateTime: horizon ? iso(horizon) : null },
          lastMessagePreview: lm.id ? {
            id: lm.id, createdDateTime: iso(Date.parse(lm.originalarrivaltime) || lm.id),
            isDeleted: !!lm.deletionInfo, messageType: system(lm.messagetype) ? 'systemEventMessage' : 'message',
            from: { user: { id: uid(lm.from), displayName: lm.imdisplayname || null } },
            body: { contentType: /^RichText/.test(lm.messagetype) ? 'html' : 'text', content: lm.content || '' },
          } : null,
        } };
      });
      const { names, me } = await profiles([...new Set(chats.flatMap(x => [
        ...x.members, x.value.lastMessagePreview && x.value.lastMessagePreview.from.user.id,
      ]))].filter(Boolean));
      for (const x of chats) {
        const unknown = () => [...x.members].filter(id => id != me && !names.has(id) && !x.names.has(id));
        if (x.one && (unknown().length || x.members.size < 2)) {
          for (const m of await chain(rdb, x.c.id)) {
            const id = uid(m.creator);
            if (id && id != me && m.imDisplayName) {
              x.members.add(id);
              if (!x.names.has(id)) x.names.set(id, m.imDisplayName);
            }
            if (!unknown().length && x.members.size > 1) break;
          }
        }
        x.value.members = [...x.members].filter(Boolean).map(id => ({
          userId: id, displayName: names.get(id) || x.names.get(id) || null,
        }));
        if (x.value.lastMessagePreview) {
          const user = x.value.lastMessagePreview.from.user;
          user.displayName = user.displayName || names.get(user.id) || null;
        }
      }
      return { me, items: chats.map(x => x.value), next: pg.next };
    }
    // The current cache wins; older caches of the same account only add messages it lacks.
    const messages = await chain(rdb, p.chat);
    for (const name of cache.older || []) {
      let db;
      try {
        db = await openName(name);
        messages.push(...await chain(db, p.chat));
      } catch (_) {
        // Older caches are optional; one that vanished or changed layout is skipped.
      } finally {
        if (db) db.close();
      }
    }
    const rows = [], seen = new Set();
    for (const m of messages) {
      if (seen.has(m.id)) continue;
      seen.add(m.id);
      if (system(m.messageType)) continue;
      rows.push({ t: time(m.originalArrivalTime), id: m.id, value: {
        id: m.id, createdDateTime: iso(m.originalArrivalTime),
        clientMessageId: typeof m.clientMessageId === 'string' ? m.clientMessageId : null,
        quotedMessageId: quoted(m),
        status: typeof m.status === 'string' ? m.status : null,
        from: { user: { id: uid(m.creator), displayName: m.imDisplayName || null } },
        body: { contentType: /^RichText/.test(m.messageType) ? 'html' : 'text', content: m.content || '' },
        deleted: !!m.deletionInfo,
      } });
    }
    pg = page(rows);
    const { names, me } = await profiles([...new Set(pg.items.map(r => r.value.from.user)
      .filter(u => !u.displayName && u.id).map(u => u.id))]);
    for (const r of pg.items) {
      const user = r.value.from.user;
      user.displayName = user.displayName || names.get(user.id) || null;
    }
    return { me, items: pg.items.map(r => r.value), next: pg.next };
  } finally { rdb.close(); }
}
