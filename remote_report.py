import array
import bisect
import collections
import gc
import gzip
import heapq
import json
import os
import re
import shutil
import signal
import struct
import subprocess
import sys
import threading
import time

# This process owns the scan and detailed results for one SSH session. Nothing is
# installed or written to disk. Requests after completion retrieve one folder.
#
# Folders are Node objects. Files are (size, name) tuples in their folder's children, which
# is much cheaper with hundreds of thousands of files; the helpers below read either.
class Node:
    __slots__ = ('name', 'parent', 'directory', 'size', 'own_size', 'files', 'children', 'incomplete', 'id')
    def __init__(self, name, parent=None):
        self.name, self.parent, self.directory, self.size, self.own_size = name, parent, True, 0, 0
        self.files, self.children, self.incomplete, self.id = 0, [], False, 0


def sort_key(child):
    if child.__class__ is Node:
        return (-child.size, child.name)
    return (-child[0], child[1])


def entry_size(child):
    return child.size if child.__class__ is Node else child[0]


def send(value):
    payload = gzip.compress(json.dumps(value, ensure_ascii=True, separators=(',', ':')).encode('utf-8'), compresslevel=3)
    sys.stdout.buffer.write(struct.pack('>I', len(payload)))
    sys.stdout.buffer.write(payload)
    sys.stdout.buffer.flush()


def folder_view(dirs, index):
    if type(index) is not int or index < 0 or index >= len(dirs):
        raise ValueError('That folder is not in the scan results.')
    node = dirs[index]
    trail, p = [], node
    while p is not None:
        trail.append({'id': p.id, 'name': p.name})
        p = p.parent
    entries = []
    entries_size = 0
    for child in node.children[:500]:
        if child.__class__ is Node:
            entries_size += child.size
            entries.append({'name': child.name, 'size': child.size, 'dir': True,
                            'id': child.id, 'files': child.files, 'incomplete': child.incomplete})
        else:
            entries_size += child[0]
            entries.append({'name': child[1], 'size': child[0], 'dir': False, 'id': 0, 'files': 1, 'incomplete': False})
    map_root = {'n': node.name, 's': node.size, 'd': True, 'i': node.id}
    queue = collections.deque([(node, map_root)])
    threshold, budget = max(node.size // 4000, 1), 12000
    while queue:
        current, mapped = queue.popleft()
        children_total = current.size - current.own_size
        if budget <= 0:
            if children_total > 0:
                mapped['o'] = children_total
            continue
        children, shown, other = [], 0, 0
        for child in current.children:
            folder = child.__class__ is Node
            size = child.size if folder else child[0]
            if size < threshold or budget <= 0:
                other = children_total - shown
                break
            shown += size
            budget -= 1
            if folder:
                item = {'n': child.name, 's': size, 'd': True, 'i': child.id}
                if child.children:
                    queue.append((child, item))
            else:
                item = {'n': child[1], 's': size}
            children.append(item)
        if children:
            mapped['c'] = children
        if other > 0:
            mapped['o'] = other
    more_count = max(0, len(node.children) - 500)
    more_size = (node.size - node.own_size) - entries_size if more_count else 0
    return {'id': index, 'trail': trail[::-1], 'size': node.size, 'files': node.files,
            'items': len(node.children), 'incomplete': node.incomplete, 'entries': entries,
            'moreCount': more_count,
            'moreSize': more_size, 'map': map_root}


# Search, for when the native scanner cannot run. It follows internal/search in the app:
# every word of the query must appear with its letters in order, whole words and word
# starts rank first, and with no words the largest files are listed. Names are joined
# into one string so a single regular expression, run in C, finds the candidates.
KINDS = {}
for kind, names in (('images', 'jpg jpeg jpe jfif png gif bmp webp tif tiff heic heif avif svg ico psd jxl raw cr2 cr3 nef arw dng orf rw2 raf'),
                    ('videos', 'mp4 m4v mkv mov avi wmv flv webm mpg mpeg m2ts mts 3gp vob ogv divx'),
                    ('audio', 'mp3 wav flac aac m4a ogg oga opus wma aif aiff alac mid midi ape'),
                    ('documents', 'pdf doc docx docm odt rtf txt md xls xlsx xlsm ods csv ppt pptx odp epub mobi azw3 pages numbers key tex'),
                    ('archives', 'zip rar 7z tar gz tgz bz2 xz zst lz4 lzma iso dmg cab')):
    for e in names.split():
        KINDS[e] = kind
SEPARATORS = set(" _-.()[]{}/\\,+&'~@#=")
SEPARATORS_BYTES = frozenset(b" _-.()[]{}/\\,+&'~@#=")


def file_ext(name):
    i = name.rfind('.')
    return name[i + 1:].lower() if 0 < i and len(name) - i <= 12 else ''


class SearchIndex:
    def __init__(self, dirs):
        gc_was_enabled = gc.isenabled()
        gc.disable()
        try:
            self.dirs = dirs
            names = []
            parents = array.array('I')
            sizes = array.array('Q')
            ids = array.array('i')
            ext_ids = array.array('I')
            starts = array.array('I')
            dir_ids = array.array('I')
            ext_to_id = {}
            id_to_ext = [None]
            id_to_kind = [None]
            types = {}
            by_ext = {}
            file_count = file_size = dir_count = dir_size = 0
            max_file_sz = -1
            max_file = None
            chunks = []
            chunk = bytearray(b'\0')
            at = 1
            chunk_limit = 4 * 1024 * 1024
            for d in dirs:
                d_id = d.id
                for c in d.children:
                    idx = len(names)
                    folder = c.__class__ is Node
                    name = c.name if folder else c[1]
                    size = c.size if folder else c[0]
                    names.append(name)
                    starts.append(at)
                    lb = name.lower().encode('utf-8')
                    chunk.extend(lb)
                    chunk.append(0)
                    at += len(lb) + 1
                    if len(chunk) >= chunk_limit:
                        chunks.append(bytes(chunk))
                        chunk.clear()
                    parents.append(d_id)
                    sizes.append(size)
                    ids.append(c.id if folder else -1)
                    if folder:
                        ext_ids.append(0)
                        dir_ids.append(idx)
                        dir_count += 1
                        dir_size += size
                    else:
                        e = file_ext(name)
                        eid = ext_to_id.get(e)
                        if eid is None:
                            eid = len(id_to_ext)
                            ext_to_id[e] = eid
                            id_to_ext.append(e)
                            k = KINDS.get(e, 'other')
                            id_to_kind.append(k)
                            t = types[e] = {'ext': e, 'kind': k, 'files': 0, 'size': 0}
                            by_ext[eid] = array.array('I', [idx])
                        else:
                            by_ext[eid].append(idx)
                            t = types[e]
                        ext_ids.append(eid)
                        file_count += 1
                        file_size += size
                        if size > max_file_sz:
                            max_file_sz = size
                            max_file = (size, -idx, idx)
                        t['files'] += 1
                        t['size'] += size
            starts.append(at)
            if chunk:
                chunks.append(bytes(chunk))
            del chunk
            self.names = names
            self.parents = parents
            self.sizes = sizes
            self.ids = ids
            self.ext_ids = ext_ids
            self.ext_to_id = ext_to_id
            self.id_to_ext = id_to_ext
            self.id_to_kind = id_to_kind
            self.blob = b''.join(chunks)
            del chunks
            self.starts = starts
            self.by_ext = by_ext
            self.dir_ids = dir_ids
            self.type_map = types
            self.types = sorted(types.values(), key=lambda t: (-t['size'], t['ext']))
            self.file_count = file_count
            self.file_size = file_size
            self.dir_count = dir_count
            self.dir_size = dir_size
            self._max_file = max_file
            self._top_files = None
            self._top_dirs = None
            self.paths = {}
        finally:
            if gc_was_enabled:
                gc.enable()
        gc.collect()

    def path(self, folder):
        p = self.paths.get(folder)
        if p is None:
            names, node = [], self.dirs[folder]
            while node is not None:
                names.append(node.name)
                node = node.parent
            names.reverse()
            p = names[0]
            for n in names[1:]:
                p = p + n if p.endswith('/') else p + '/' + n
            self.paths[folder] = p
        return p

    def _top_from_indices(self, indices_iter, limit):
        sizes = self.sizes
        heap = []
        heappush = heapq.heappush
        heapreplace = heapq.heapreplace
        for i in indices_iter:
            item = (sizes[i], -i, i)
            if len(heap) < limit:
                heappush(heap, item)
            elif item > heap[0]:
                heapreplace(heap, item)
        heap.sort(reverse=True)
        return heap

    def _matching_ext_ids(self, exts, want_kind):
        ext_to_id = self.ext_to_id
        id_to_kind = self.id_to_kind
        selected = []
        if exts:
            for e in exts:
                eid = ext_to_id.get(e)
                if eid is not None and (not want_kind or id_to_kind[eid] == want_kind):
                    selected.append(eid)
        elif want_kind:
            for eid in range(1, len(id_to_kind)):
                if id_to_kind[eid] == want_kind:
                    selected.append(eid)
        return selected

    def search(self, q):
        text = q.get('text') or ''
        if not isinstance(text, str):
            raise ValueError('Invalid search.')
        words = text.lower().split()
        kind = q.get('kind') or ''
        exts = set(str(e).strip().lstrip('.').lower() for e in (q.get('exts') or []) if str(e).strip('. '))
        limit = max(1, min(int(q.get('limit') or 1000), 5000))
        by_size = q.get('sort') == 'size' or not words
        dirs_ok = bool((kind in ('', 'all') and words) or kind == 'folders') and not exts
        files_ok = kind != 'folders'
        want_kind = kind if kind not in ('', 'all', 'files', 'folders') else None

        n_entries = len(self.names)
        best = []
        total = 0
        total_size = 0

        if any('\0' in w for w in words):
            pass
        elif not words:
            if not files_ok:
                # kind == 'folders'
                if dirs_ok:
                    total = self.dir_count
                    total_size = self.dir_size
                    if self._top_dirs is None:
                        self._top_dirs = self._top_from_indices(self.dir_ids, 5000)
                    best = self._top_dirs[:limit]
            elif not exts and not want_kind:
                # Unfiltered files (including RemoteTree::types with limit=1)
                total = self.file_count
                total_size = self.file_size
                if limit == 1:
                    best = [self._max_file] if self._max_file is not None else []
                else:
                    if self._top_files is None:
                        ext_ids = self.ext_ids
                        self._top_files = self._top_from_indices(
                            (i for i in range(n_entries) if ext_ids[i] != 0), 5000
                        )
                    best = self._top_files[:limit]
            else:
                selected_eids = self._matching_ext_ids(exts, want_kind)
                if selected_eids:
                    type_map = self.type_map
                    id_to_ext = self.id_to_ext
                    by_ext = self.by_ext
                    for eid in selected_eids:
                        t = type_map[id_to_ext[eid]]
                        total += t['files']
                        total_size += t['size']
                    sizes = self.sizes
                    heappush = heapq.heappush
                    heapreplace = heapq.heapreplace
                    for eid in selected_eids:
                        for i in by_ext[eid]:
                            item = (sizes[i], -i, i)
                            if len(best) < limit:
                                heappush(best, item)
                            elif item > best[0]:
                                heapreplace(best, item)
                    best.sort(reverse=True)
        else:
            ordered = sorted(words, key=len, reverse=True)
            ordered_chars = [tuple(ch.encode('utf-8') for ch in w) for w in ordered]
            words_bytes = [w.encode('utf-8') for w in words]
            words_ascii = all(w.isascii() for w in words)
            blob = self.blob
            starts = self.starts
            names = self.names
            sizes = self.sizes
            score_slice = self._score_slice

            def subseq_all(s, toks_chars):
                for chs in toks_chars:
                    pos = 0
                    for cb in chs:
                        pos = s.find(cb, pos)
                        if pos < 0:
                            return False
                        pos += len(cb)
                return True

            # When a selective category/extension/folder filter narrows candidates to <= 12.5%
            # of the tree, scan only those buckets directly instead of the full filename blob.
            buckets = None
            if not files_ok:
                buckets = [self.dir_ids] if dirs_ok else []
            elif exts or want_kind:
                selected_eids = self._matching_ext_ids(exts, want_kind)
                bucket_count = sum(len(self.by_ext[eid]) for eid in selected_eids)
                if bucket_count <= n_entries // 8:
                    buckets = [self.by_ext[eid] for eid in selected_eids]

            heappush = heapq.heappush
            heapreplace = heapq.heapreplace
            if buckets is not None:
                for bucket in buckets:
                    for i in bucket:
                        s = blob[starts[i]:starts[i + 1] - 1]
                        if not subseq_all(s, ordered_chars):
                            continue
                        total += 1
                        sz = sizes[i]
                        total_size += sz
                        if by_size:
                            item = (sz, -i, i)
                        else:
                            item = (score_slice(s, words, words_bytes, words_ascii), -len(names[i]), sz, -i, i)
                        if len(best) < limit:
                            heappush(best, item)
                        elif item > best[0]:
                            heapreplace(best, item)
                best.sort(reverse=True)
            else:
                first = ordered[0]
                ext_ids = self.ext_ids
                id_to_kind = self.id_to_kind
                want_ext_ids = {self.ext_to_id[e] for e in exts if e in self.ext_to_id} if exts else None
                bisect_right = bisect.bisect_right

                if first.isascii():
                    first_b = first.encode('ascii')
                    rest_chars = ordered_chars[1:]
                    # Entry-anchored negated-class regex cannot backtrack (strictly O(|blob|)),
                    # and matches at most once per filename entry.
                    if len(first_b) == 1:
                        pat = re.compile(re.escape(first_b) + b'[^\0]*')
                        offset = 0
                    else:
                        pat = re.compile(b'\0' + b''.join(b'[^\0' + re.escape(bytes([b])) + b']*' + re.escape(bytes([b])) for b in first_b))
                        offset = 1

                    for m in pat.finditer(blob):
                        i = bisect_right(starts, m.start() + offset) - 1
                        eid = ext_ids[i]
                        if eid == 0:
                            if not dirs_ok:
                                continue
                        else:
                            if not files_ok or (want_kind and id_to_kind[eid] != want_kind):
                                continue
                            if want_ext_ids is not None and eid not in want_ext_ids:
                                continue
                        s = blob[starts[i]:starts[i + 1] - 1]
                        if rest_chars and not subseq_all(s, rest_chars):
                            continue
                        total += 1
                        sz = sizes[i]
                        total_size += sz
                        if by_size:
                            item = (sz, -i, i)
                        else:
                            item = (score_slice(s, words, words_bytes, words_ascii), -len(names[i]), sz, -i, i)
                        if len(best) < limit:
                            heappush(best, item)
                        elif item > best[0]:
                            heapreplace(best, item)
                else:
                    # Non-ASCII query: anchor on the first multi-byte UTF-8 character in `first`
                    # via C-level bytes.find (UTF-8 is self-synchronizing, so multi-byte matches
                    # only align on true code point boundaries), jumping straight to starts[i + 1]
                    # so each entry is checked at most once.
                    anchor = next(ch for ch in first if not ch.isascii()).encode('utf-8')
                    pos = blob.find(anchor, 1)
                    while pos >= 0:
                        i = bisect_right(starts, pos) - 1
                        next_pos = starts[i + 1]
                        eid = ext_ids[i]
                        if eid == 0:
                            ok = dirs_ok
                        else:
                            ok = files_ok and (not want_kind or id_to_kind[eid] == want_kind) and (want_ext_ids is None or eid in want_ext_ids)
                        if ok:
                            s = blob[starts[i]:next_pos - 1]
                            if subseq_all(s, ordered_chars):
                                total += 1
                                sz = sizes[i]
                                total_size += sz
                                if by_size:
                                    item = (sz, -i, i)
                                else:
                                    item = (score_slice(s, words, words_bytes, words_ascii), -len(names[i]), sz, -i, i)
                                if len(best) < limit:
                                    heappush(best, item)
                                elif item > best[0]:
                                    heapreplace(best, item)
                        pos = blob.find(anchor, next_pos)
                best.sort(reverse=True)

        result = []
        for h in best:
            i = h[-1]
            name = self.names[i]
            hit = {'name': name, 'path': self.path(self.parents[i]), 'size': self.sizes[i], 'parent': self.parents[i]}
            if self.ids[i] >= 0:
                hit['dir'], hit['id'] = True, self.ids[i]
            if words:
                hit['match'] = self.positions(name, words)
            result.append(hit)
        out = {'hits': result, 'total': total, 'totalSize': total_size, 'sort': 'size' if by_size else 'match',
               'files': not words and kind in ('', 'all') and not exts}
        if q.get('types'):
            out['types'] = self.types[:200]
        return out

    @staticmethod
    def _score_str(lower, words):
        total = 0
        seps = SEPARATORS
        for w in words:
            at = lower.find(w)
            if at >= 0:
                while at >= 0:
                    if at == 0 or lower[at - 1] in seps:
                        total += 16 * len(w) + 24 + (20 if at == 0 else 16)
                        break
                    at = lower.find(w, at + 1)
                else:
                    total += 16 * len(w) + 24
                continue
            pos = 0
            start = -1
            prev = -1
            gaps = 0
            matched = 0
            for ch in w:
                p = lower.find(ch, pos)
                if p < 0:
                    break
                if start < 0:
                    start = p
                elif p - prev > 1:
                    gaps += 1
                prev = p
                pos = p + 1
                matched += 1
            if matched:
                sc = 16 * matched
                if start == 0:
                    sc += 20
                elif lower[start - 1] in seps:
                    sc += 16
                sc -= 3 * gaps + (prev - start + 1 - matched)
                total += sc
        return total

    @classmethod
    def _score_slice(cls, s, words, words_bytes, words_ascii):
        if words_ascii and s.isascii():
            total = 0
            seps = SEPARATORS_BYTES
            for wb in words_bytes:
                at = s.find(wb)
                if at >= 0:
                    while at >= 0:
                        if at == 0 or s[at - 1] in seps:
                            total += 16 * len(wb) + 24 + (20 if at == 0 else 16)
                            break
                        at = s.find(wb, at + 1)
                    else:
                        total += 16 * len(wb) + 24
                    continue
                pos = 0
                start = -1
                prev = -1
                gaps = 0
                matched = 0
                for b in wb:
                    p = s.find(b, pos)
                    if p < 0:
                        break
                    if start < 0:
                        start = p
                    elif p - prev > 1:
                        gaps += 1
                    prev = p
                    pos = p + 1
                    matched += 1
                if matched:
                    sc = 16 * matched
                    if start == 0:
                        sc += 20
                    elif s[start - 1] in seps:
                        sc += 16
                    sc -= 3 * gaps + (prev - start + 1 - matched)
                    total += sc
            return total
        return cls._score_str(s.decode('utf-8'), words)

    @staticmethod
    def find(lower, word):
        # An exact occurrence at a word start, then anywhere; else the letters in order.
        at, first = lower.find(word), -1
        while at >= 0:
            if first < 0:
                first = at
            if at == 0 or lower[at - 1] in SEPARATORS:
                return range(at, at + len(word)), True
            at = lower.find(word, at + 1)
        if first >= 0:
            return range(first, first + len(word)), True
        pos = []
        idx = 0
        for ch in word:
            p = lower.find(ch, idx)
            if p < 0:
                break
            pos.append(p)
            idx = p + 1
        return pos, False

    def score(self, name, words):
        return self._score_str(name.lower(), words)

    def positions(self, name, words):
        lower = name.lower()
        if len(lower) != len(name):
            return []
        out = set()
        for w in words:
            out.update(self.find(lower, w)[0])
        return sorted(out)


def run():
    os.environ['LC_ALL'] = 'C'
    root_path, one_fs = sys.argv[1], sys.argv[2] == '1'
    if not shutil.which('find'):
        print('SSE2 unavailable', flush=True)
        return
    if not os.path.isdir(root_path):
        print('SSE2 gzip', flush=True)
        send({'type': 'error', 'error': 'The remote path must be a directory.'})
        return
    probe = subprocess.run(['find', root_path, '-maxdepth', '0', '-printf', ''], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if probe.returncode:
        print('SSE2 unavailable', flush=True)
        return
    print('SSE2 gzip', flush=True)
    root = Node(root_path)
    dirs, stack, seen = [root], [root], set()
    errors, error_paths = [], []
    error_count, bad = 0, 0
    progress = {'mode': 'remote', 'files': 0, 'directories': 0, 'entries': 0, 'bytes': 0}
    if one_fs and os.path.ismount(root_path):
        stat = os.statvfs(root_path)
        progress['expected'] = max(0, stat.f_files - stat.f_ffree)
    command = ['find', '-H', root_path]
    if one_fs:
        command += ['-xdev']
    command += ['(', '-type', 'f', '-links', '+1', '-printf', r'h %D:%i %b %d %f\0', ')', '-o', '-printf', r'%y %b %d %f\0']
    proc = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    def stop(signum, frame):
        if proc.poll() is None:
            proc.terminate()
        raise SystemExit(0)
    for name in ('SIGHUP', 'SIGTERM', 'SIGINT'):
        if hasattr(signal, name):
            signal.signal(getattr(signal, name), stop)
    def collect_errors():
        nonlocal error_count
        for raw in proc.stderr:
            line = raw.decode('utf-8', 'replace').strip()
            if not line.startswith('find:'):
                continue
            error_count += 1
            if len(errors) < 200:
                errors.append(line)
            if line.startswith("find: '"):
                end = line.rfind("': ")
                if end >= 7 and len(error_paths) < 100000:
                    error_paths.append(line[7:end])
    error_reader = threading.Thread(target=collect_errors, daemon=True)
    error_reader.start()
    last_report = time.monotonic()
    send({'type': 'progress', 'progress': progress})
    try:
        gc_was_enabled = gc.isenabled()
        gc.disable()
        try:
            pending = b''
            entries = files = directories = total = 0
            max_blocks = (2**63 - 1) // 512
            decode = bytes.decode
            while True:
                chunk = proc.stdout.read1(256 * 1024)
                if not chunk:
                    break
                records = (pending + chunk).split(b'\0')
                pending = records.pop()
                # The hot loop: one find record each, so it avoids function calls and objects
                # for files. Records are "<type> <blocks> <depth> <name>", or for files with
                # several hard links "h <dev:inode> <blocks> <depth> <name>".
                for raw in records:
                    try:
                        if raw[:1] == b'h':
                            kind, inode, blocks, depth, name = raw.split(b' ', 4)
                        else:
                            kind, blocks, depth, name = raw.split(b' ', 3)
                            inode = None
                        blocks, depth = int(blocks), int(depth)
                    except ValueError:
                        bad += 1
                        continue
                    if blocks < 0 or blocks > max_blocks or depth < 0 or depth > 4096 or not name or (depth and b'/' in name):
                        bad += 1
                        continue
                    entries += 1
                    size = blocks * 512
                    if depth == 0:
                        if kind == b'd':
                            root.size += size
                            root.own_size += size
                            total += size
                        continue
                    if depth > len(stack):
                        bad += 1
                        continue
                    if len(stack) > depth:
                        del stack[depth:]
                    if kind == b'l':
                        continue
                    parent = stack[-1]
                    name = decode(name, 'utf-8', 'replace')
                    if kind == b'd':
                        node = Node(name, parent)
                        node.size = size
                        node.own_size = size
                        node.id = len(dirs)
                        dirs.append(node)
                        parent.children.append(node)
                        stack.append(node)
                        directories += 1
                    else:
                        if inode is not None:
                            if inode in seen:
                                size = 0
                            else:
                                seen.add(inode)
                        parent.children.append((size, name))
                        parent.files += 1
                        parent.size += size
                        files += 1
                    total += size
                now = time.monotonic()
                if now - last_report >= 0.75:
                    progress.update(entries=entries, files=files, directories=directories, bytes=total)
                    send({'type': 'progress', 'progress': progress})
                    last_report = now
            progress.update(entries=entries, files=files, directories=directories, bytes=total)
            if pending:
                bad += 1
            code = proc.wait()
            error_reader.join()
            if bad:
                error_count += 1
                errors.append(str(bad) + ' unreadable entries in the server listing')
            if code and not error_count:
                error_count += 1
                errors.append('The server listing ended with exit status ' + str(code))
            if error_paths:
                prefix = root_path.rstrip('/') + '/'
                prefix_len = len(prefix)
                child_maps = {}
                for p in error_paths:
                    if p == root_path:
                        rel = ''
                    elif p.startswith(prefix):
                        rel = p[prefix_len:]
                    else:
                        continue
                    node = root
                    if rel:
                        for part in rel.split('/'):
                            if not part:
                                continue
                            cmap = child_maps.get(node.id)
                            if cmap is None:
                                cmap = {c.name: c for c in node.children if c.__class__ is Node}
                                child_maps[node.id] = cmap
                            nxt = cmap.get(part)
                            if nxt is None:
                                break
                            node = nxt
                    while node is not None and not node.incomplete:
                        node.incomplete = True
                        node = node.parent
                child_maps.clear()
                del child_maps
            if error_count:
                root.incomplete = True
            # Children precede parents in this reverse pass, so each subtree is summed once.
            for node in reversed(dirs):
                node.children.sort(key=sort_key)
                if node.parent is not None:
                    node.parent.size += node.size
                    node.parent.files += node.files
            seen.clear()
            del seen
            error_paths.clear()
            del error_paths
            stack.clear()
            del stack
        finally:
            if gc_was_enabled:
                gc.enable()
        gc.collect()
        send({'type': 'done', 'view': folder_view(dirs, 0), 'progress': progress,
              'errors': errors, 'errorCount': error_count, 'features': ['search']})
        index = None
        for line in sys.stdin:
            if len(line) > 4096:
                raise ValueError('Report request is too large.')
            request = json.loads(line)
            if request.get('type') == 'close':
                return
            try:
                if request.get('type') == 'search':
                    if index is None:
                        index = SearchIndex(dirs)
                    send({'type': 'search', 'search': index.search(request.get('query') or {})})
                    continue
                if request.get('type') != 'view':
                    raise ValueError('The server scanner does not understand the request %s.' % request.get('type'))
                send({'type': 'view', 'view': folder_view(dirs, request.get('id'))})
            except (ValueError, TypeError) as err:
                send({'type': 'error', 'error': str(err)})
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=1)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

try:
    run()
except (BrokenPipeError, EOFError):
    pass
except Exception as err:
    try:
        send({'type': 'error', 'error': str(err)})
    except BrokenPipeError:
        pass
