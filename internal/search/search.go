// Package search finds entries of a completed Linux server scan by name and type.
// A fuzzy match contains the query letters in order. Consecutive letters and word
// starts rank first.
//
// An Index stores every entry in a few flat arrays, about 23 bytes plus the name each,
// instead of a tree of nodes, and is searched on every core.
package search

import (
	"bytes"
	"cmp"
	"context"
	"path"
	"runtime"
	"slices"
	"strings"
	"sync"
	"unicode"
	"unicode/utf8"
)

// Kind is a broad file type, decided by the extension.
type Kind uint8

const (
	Other Kind = iota
	Image
	Video
	Audio
	Document
	Archive
)

var kindNames = [...]string{"other", "images", "videos", "audio", "documents", "archives"}

func (k Kind) String() string {
	if int(k) < len(kindNames) {
		return kindNames[k]
	}
	return "other"
}

var kinds = map[string]Kind{}

func init() {
	// .ts is left out of videos: on most computers it is TypeScript.
	for k, list := range map[Kind]string{
		Image:    "jpg jpeg jpe jfif png gif bmp webp tif tiff heic heif avif svg ico psd jxl raw cr2 cr3 nef arw dng orf rw2 raf",
		Video:    "mp4 m4v mkv mov avi wmv flv webm mpg mpeg m2ts mts 3gp vob ogv divx",
		Audio:    "mp3 wav flac aac m4a ogg oga opus wma aif aiff alac mid midi ape",
		Document: "pdf doc docx docm odt rtf txt md xls xlsx xlsm ods csv ppt pptx odp epub mobi azw3 pages numbers key tex",
		Archive:  "zip rar 7z tar gz tgz bz2 xz zst lz4 lzma iso dmg cab",
	} {
		for _, e := range strings.Fields(list) {
			kinds[e] = k
		}
	}
}

// extBytes returns the extension of name without the dot, as the window's treemap colours
// it: a name that starts with a dot or whose extension is longer than 11 characters has none.
func extBytes(name string) string {
	i := strings.LastIndexByte(name, '.')
	if i <= 0 || len(name)-i > 12 {
		return ""
	}
	return name[i+1:]
}

// extSlice returns the extension bytes of name without the dot.
func extSlice(name []byte) []byte {
	i := bytes.LastIndexByte(name, '.')
	if i <= 0 || len(name)-i > 12 {
		return nil
	}
	return name[i+1:]
}

// KindOf returns the broad type of a file name.
func KindOf(name string) Kind {
	e := extBytes(name)
	if e == "" {
		return Other
	}
	if k, ok := kinds[e]; ok {
		return k
	}
	return kinds[strings.ToLower(e)]
}

func kindOfBytes(name []byte) Kind {
	e := extSlice(name)
	if len(e) == 0 {
		return Other
	}
	if k, ok := kinds[string(e)]; ok {
		return k
	}
	var buf [16]byte
	lb := lowerASCIIInto(buf[:0], e)
	if k, ok := kinds[string(lb)]; ok {
		return k
	}
	return kinds[strings.ToLower(string(e))]
}

func lowerASCIIInto(dst, src []byte) []byte {
	for _, c := range src {
		if c-'A' < 26 {
			c += 'a' - 'A'
		}
		dst = append(dst, c)
	}
	return dst
}

// Flags in Index.info.
const (
	infoDir   = 1 << 0
	infoWide  = 1 << 1 // the name has bytes outside ASCII
	kindShift = 4
)

// maxName is the longest name kept, in bytes. File systems allow at most 255 characters.
const maxName = 1<<16 - 1

// Index holds every entry of a scan. Folders are known by the scan's folder ids, and each
// entry records the id of the folder holding it.
//
// Once built, an index is immutable.
type Index struct {
	names  []byte
	start  []uint32 // entry i's name is names[start[i]:start[i]+nlen[i]]
	nlen   []uint16
	parent []int32 // folder id holding the entry, -1 for the root
	id     []int32 // folder id for folders, -1 for files
	size   []int64
	info   []uint8
	folder []int32 // folder id -> entry, -1 if unknown
	types  []TypeStat

	fileCount  int
	fileSize   int64
	dirCount   int
	dirSize    int64
	maxFile    candidate
	hasMaxFile bool

	topFilesOnce sync.Once
	topFiles     []candidate
	topDirsOnce  sync.Once
	topDirs      []candidate

	byExtOnce  sync.Once
	byExt      map[string][]int32
	extsByKind [6][]string
}

// TypeStat totals the files with one extension.
type TypeStat struct {
	Ext   string `json:"ext"`
	Kind  string `json:"kind"`
	Files int    `json:"files"`
	Size  int64  `json:"size"`
}

// Builder makes an Index. Add each entry once; the order does not matter.
type Builder struct {
	x     *Index
	types typeCounter
}

// NewBuilder starts an index. entries and nameBytes are hints for the totals.
func NewBuilder(entries, nameBytes int) *Builder {
	return &Builder{
		x: &Index{
			names:  make([]byte, 0, nameBytes),
			start:  make([]uint32, 0, entries),
			nlen:   make([]uint16, 0, entries),
			parent: make([]int32, 0, entries),
			id:     make([]int32, 0, entries),
			size:   make([]int64, 0, entries),
			info:   make([]uint8, 0, entries),
		},
		types: typeCounter{},
	}
}

func nameInfo(name string, dir bool) uint8 {
	var info uint8
	for i := 0; i < len(name); i++ {
		if name[i] >= utf8.RuneSelf {
			info |= infoWide
			break
		}
	}
	if dir {
		return info | infoDir
	}
	return info | uint8(KindOf(name))<<kindShift
}

func nameInfoBytes(name []byte, dir bool) uint8 {
	var info uint8
	for _, b := range name {
		if b >= utf8.RuneSelf {
			info |= infoWide
			break
		}
	}
	if dir {
		return info | infoDir
	}
	return info | uint8(kindOfBytes(name))<<kindShift
}

// Add records one entry. parent is the id of the folder holding it, or -1 for the root. For
// a folder, id is its own folder id.
func (b *Builder) Add(name string, parent int, size int64, dir bool, id int) {
	x := b.x
	if len(name) > maxName || len(x.names)+len(name) > 1<<32-1 {
		return // over 4 GB of names; the rest cannot be searched
	}
	entry := int32(len(x.start))
	x.start = append(x.start, uint32(len(x.names)))
	x.nlen = append(x.nlen, uint16(len(name)))
	x.names = append(x.names, name...)
	x.parent = append(x.parent, int32(parent))
	x.size = append(x.size, size)
	x.info = append(x.info, nameInfo(name, dir))
	if dir {
		x.id = append(x.id, int32(id))
		for len(x.folder) <= id {
			x.folder = append(x.folder, -1)
		}
		x.folder[id] = entry
		if parent >= 0 {
			x.dirCount++
			x.dirSize += size
		}
	} else {
		x.id = append(x.id, -1)
		b.types.add(name, size)
		if parent >= 0 {
			x.fileCount++
			x.fileSize += size
			if !x.hasMaxFile || size > x.maxFile.size {
				x.maxFile = candidate{entry: entry, nameLen: int32(len(name)), size: size}
				x.hasMaxFile = true
			}
		}
	}
}

// AddBytes records one entry without requiring a Go string allocation for name.
func (b *Builder) AddBytes(name []byte, parent int, size int64, dir bool, id int) {
	x := b.x
	if len(name) > maxName || len(x.names)+len(name) > 1<<32-1 {
		return
	}
	entry := int32(len(x.start))
	x.start = append(x.start, uint32(len(x.names)))
	x.nlen = append(x.nlen, uint16(len(name)))
	x.names = append(x.names, name...)
	x.parent = append(x.parent, int32(parent))
	x.size = append(x.size, size)
	x.info = append(x.info, nameInfoBytes(name, dir))
	if dir {
		x.id = append(x.id, int32(id))
		for len(x.folder) <= id {
			x.folder = append(x.folder, -1)
		}
		x.folder[id] = entry
		if parent >= 0 {
			x.dirCount++
			x.dirSize += size
		}
	} else {
		x.id = append(x.id, -1)
		b.types.addBytes(name, size)
		if parent >= 0 {
			x.fileCount++
			x.fileSize += size
			if !x.hasMaxFile || size > x.maxFile.size {
				x.maxFile = candidate{entry: entry, nameLen: int32(len(name)), size: size}
				x.hasMaxFile = true
			}
		}
	}
}

// Finish returns the index. The builder must not be used afterwards.
func (b *Builder) Finish() *Index {
	x := b.x
	x.types = b.types.list()
	b.x, b.types = nil, nil
	return x
}

// typeCounter totals files by extension. Extensions differing only in case are one type.
type typeCounter map[string]*TypeStat

func (c typeCounter) add(name string, size int64) {
	e := extBytes(name)
	t := c[e]
	if t == nil {
		lower := strings.ToLower(e)
		if t = c[lower]; t == nil {
			t = &TypeStat{Ext: lower, Kind: KindOf(name).String()}
			c[lower] = t
		}
		c[e] = t
	}
	t.Files++
	t.Size += size
}

func (c typeCounter) addBytes(name []byte, size int64) {
	e := extSlice(name)
	t := c[string(e)]
	if t == nil {
		var buf [16]byte
		lb := lowerASCIIInto(buf[:0], e)
		if t = c[string(lb)]; t == nil {
			lower := strings.ToLower(string(e))
			if t = c[lower]; t == nil {
				t = &TypeStat{Ext: lower, Kind: kindOfBytes(name).String()}
				c[lower] = t
			}
		}
		c[string(e)] = t
	}
	t.Files++
	t.Size += size
}

func (c typeCounter) list() []TypeStat {
	out := []TypeStat{}
	seen := map[*TypeStat]bool{}
	for _, t := range c {
		if !seen[t] {
			seen[t] = true
			out = append(out, *t)
		}
	}
	sortTypes(out)
	return out
}

func sortTypes(t []TypeStat) {
	slices.SortFunc(t, func(a, b TypeStat) int {
		if c := cmp.Compare(b.Size, a.Size); c != 0 {
			return c
		}
		return strings.Compare(a.Ext, b.Ext)
	})
}

func (x *Index) name(i int) []byte {
	s := x.start[i]
	return x.names[s : s+uint32(x.nlen[i])]
}

// trail returns a folder path in root-to-leaf order. A name can be missing
// when the builder reached its storage limit.
func (x *Index) trail(id int) []string {
	var names []string
	for id >= 0 && id < len(x.folder) && len(names) < len(x.folder) {
		entry := x.folder[id]
		if entry < 0 {
			break
		}
		names = append(names, string(x.name(int(entry))))
		id = int(x.parent[entry])
	}
	slices.Reverse(names)
	return names
}

// Types returns the extensions of the indexed files, largest total first.
func (x *Index) Types(limit int) []TypeStat {
	if limit <= 0 || limit > len(x.types) {
		limit = len(x.types)
	}
	return slices.Clone(x.types[:limit])
}

// Query is a search. Text is matched against names; Kind is "", "all", "files", "folders"
// or a Kind name such as "videos"; Exts limits files to those extensions. Results come best
// match first, or largest first when Sort is "size" or there is no text.
type Query struct {
	Text  string   `json:"text"`
	Kind  string   `json:"kind,omitempty"`
	Exts  []string `json:"exts,omitempty"`
	Sort  string   `json:"sort,omitempty"`
	Limit int      `json:"limit,omitempty"`
	Types bool     `json:"types,omitempty"` // also return the largest file types

}

// Hit is one result. Path is the folder holding it. Match lists the matched characters of
// Name, counted in Unicode code points.
type Hit struct {
	Name   string `json:"name"`
	Path   string `json:"path"`
	Size   int64  `json:"size"`
	Dir    bool   `json:"dir,omitempty"`
	ID     int    `json:"id,omitempty"`
	Parent int    `json:"parent"`
	Match  []int  `json:"match,omitempty"`
}

// Result is the best Limit hits, with the count and total size of every match.
type Result struct {
	Hits      []Hit      `json:"hits"`
	Total     int        `json:"total"`
	TotalSize int64      `json:"totalSize"`
	Sort      string     `json:"sort"`
	Files     bool       `json:"files,omitempty"` // an empty query lists only files
	Types     []TypeStat `json:"types,omitempty"`
}

const (
	DefaultLimit = 1000
	MaxLimit     = 5000
	// TypeLimit is how many extensions a query with Types returns.
	TypeLimit = 200
)

type filter struct {
	dirs, files bool
	kind        int // -1 for any
	exts        []string
}

func newFilter(q Query, hasText bool) filter {
	f := filter{dirs: true, files: true, kind: -1}
	switch q.Kind {
	case "", "all":
		if !hasText {
			f.dirs = false // with nothing typed, list the largest files
		}
	case "files":
		f.dirs = false
	case "folders":
		f.files = false
	default:
		f.dirs = false
		f.kind = -2 // an unknown kind matches nothing
		for k, n := range kindNames {
			if n == q.Kind && k != int(Other) {
				f.kind = k
			}
		}
	}
	for _, e := range q.Exts {
		e = strings.ToLower(strings.TrimPrefix(strings.TrimSpace(e), "."))
		if e != "" {
			f.exts = append(f.exts, e)
		}
	}
	if len(f.exts) > 0 {
		f.dirs = false
	}
	return f
}

func (f *filter) accept(info uint8, name []byte) bool {
	if info&infoDir != 0 {
		return f.dirs
	}
	if !f.files {
		return false
	}
	if f.kind != -1 && int(info>>kindShift) != f.kind {
		return false
	}
	if len(f.exts) == 0 {
		return true
	}
	i := bytes.LastIndexByte(name, '.')
	if i <= 0 || len(name)-i > 12 {
		return false
	}
	e := name[i+1:]
	for _, want := range f.exts {
		if len(want) == len(e) && equalFold(e, want) {
			return true
		}
	}
	return false
}

// equalFold compares ASCII letters without case; want is lower case.
func equalFold(b []byte, want string) bool {
	for i := range b {
		c := b[i]
		if c-'A' < 26 {
			c += 'a' - 'A'
		}
		if c != want[i] {
			return false
		}
	}
	return true
}

type candidate struct {
	entry   int32
	score   int32
	nameLen int32
	size    int64
}

// before reports whether a ranks ahead of b.
func before(a, b candidate, bySize bool) bool {
	if !bySize {
		if a.score != b.score {
			return a.score > b.score
		}
		if a.nameLen != b.nameLen {
			return a.nameLen < b.nameLen
		}
	}
	if a.size != b.size {
		return a.size > b.size
	}
	return a.entry < b.entry
}

// top keeps the best candidates in a heap whose first element ranks last.
type top struct {
	items  []candidate
	limit  int
	bySize bool
}

func (t *top) worse(i, j int) bool { return before(t.items[j], t.items[i], t.bySize) }

func (t *top) push(c candidate) {
	if len(t.items) < t.limit {
		t.items = append(t.items, c)
		for i := len(t.items) - 1; i > 0; {
			p := (i - 1) / 2
			if !t.worse(i, p) {
				break
			}
			t.items[i], t.items[p] = t.items[p], t.items[i]
			i = p
		}
		return
	}
	if !before(c, t.items[0], t.bySize) {
		return
	}
	t.items[0] = c
	for i, n := 0, len(t.items); ; {
		l, r, m := 2*i+1, 2*i+2, i
		if l < n && t.worse(l, m) {
			m = l
		}
		if r < n && t.worse(r, m) {
			m = r
		}
		if m == i {
			break
		}
		t.items[i], t.items[m] = t.items[m], t.items[i]
		i = m
	}
}

type plan struct {
	toks   []token
	f      filter
	limit  int
	bySize bool
	wide   bool
}

func (x *Index) getTopDirs() []candidate {
	x.topDirsOnce.Do(func() {
		tp := top{limit: MaxLimit, bySize: true}
		for _, e := range x.folder {
			if e < 0 || x.parent[e] < 0 {
				continue
			}
			tp.push(candidate{entry: e, nameLen: int32(x.nlen[e]), size: x.size[e]})
		}
		all := tp.items
		slices.SortFunc(all, func(a, b candidate) int {
			if before(a, b, true) {
				return -1
			}
			return 1
		})
		x.topDirs = all
	})
	return x.topDirs
}

func (x *Index) getTopFiles() []candidate {
	x.topFilesOnce.Do(func() {
		n := len(x.info)
		workers := runtime.GOMAXPROCS(0)
		if n < 1<<15 {
			workers = 1
		}
		parts := make([][]candidate, workers)
		chunk := (n + workers - 1) / workers
		var wg sync.WaitGroup
		for w := range workers {
			wg.Add(1)
			go func() {
				defer wg.Done()
				tp := top{limit: MaxLimit, bySize: true}
				for i, end := w*chunk, min(n, (w+1)*chunk); i < end; i++ {
					if x.parent[i] < 0 || x.info[i]&infoDir != 0 {
						continue
					}
					tp.push(candidate{entry: int32(i), nameLen: int32(x.nlen[i]), size: x.size[i]})
				}
				parts[w] = tp.items
			}()
		}
		wg.Wait()
		var all []candidate
		for _, p := range parts {
			all = append(all, p...)
		}
		slices.SortFunc(all, func(a, b candidate) int {
			if before(a, b, true) {
				return -1
			}
			return 1
		})
		if len(all) > MaxLimit {
			all = all[:MaxLimit]
		}
		x.topFiles = all
	})
	return x.topFiles
}

func (x *Index) initByExt() {
	x.byExtOnce.Do(func() {
		byExt := make(map[string][]int32, len(x.types))
		for _, t := range x.types {
			byExt[t.Ext] = make([]int32, 0, t.Files)
		}
		var lowerBuf [16]byte
		for i := range x.info {
			if x.parent[i] < 0 || x.info[i]&infoDir != 0 {
				continue
			}
			e := extSlice(x.name(i))
			if len(e) == 0 {
				byExt[""] = append(byExt[""], int32(i))
				continue
			}
			lb := lowerASCIIInto(lowerBuf[:0], e)
			if _, ok := byExt[string(lb)]; ok {
				byExt[string(lb)] = append(byExt[string(lb)], int32(i))
				continue
			}
			key := strings.ToLower(string(e))
			byExt[key] = append(byExt[key], int32(i))
		}
		var extsByKind [6][]string
		for _, t := range x.types {
			if k, ok := kinds[t.Ext]; ok && k != Other {
				extsByKind[k] = append(extsByKind[k], t.Ext)
			}
		}
		x.byExt = byExt
		x.extsByKind = extsByKind
	})
}

func (x *Index) matchingExts(f *filter) []string {
	x.initByExt()
	if len(f.exts) > 0 {
		out := make([]string, 0, len(f.exts))
		seen := make(map[string]struct{}, len(f.exts))
		for _, e := range f.exts {
			if _, dup := seen[e]; dup {
				continue
			}
			seen[e] = struct{}{}
			if len(x.byExt[e]) == 0 {
				continue
			}
			if f.kind >= 0 && int(kinds[e]) != f.kind {
				continue
			}
			out = append(out, e)
		}
		return out
	}
	if f.kind >= 0 && f.kind < len(x.extsByKind) {
		return x.extsByKind[f.kind]
	}
	return nil
}

// Search runs q against one scan.
func (x *Index) Search(ctx context.Context, q Query) (Result, error) {
	if err := ctx.Err(); err != nil {
		return Result{}, err
	}
	p := plan{toks: parseTokens(q.Text)}
	p.limit = q.Limit
	if p.limit <= 0 {
		p.limit = DefaultLimit
	}
	p.limit = min(p.limit, MaxLimit)
	p.bySize = q.Sort == "size" || len(p.toks) == 0
	p.f = newFilter(q, len(p.toks) > 0)
	for _, t := range p.toks {
		p.wide = p.wide || t.wide
	}
	res := Result{Sort: "match", Files: len(p.toks) == 0 && (q.Kind == "" || q.Kind == "all") && len(p.f.exts) == 0}
	if p.bySize {
		res.Sort = "size"
	}
	if q.Types {
		res.Types = x.Types(TypeLimit)
	}
	n := len(x.info)
	toks, f := p.toks, &p.f
	var all []candidate

	switch {
	case !f.files && !f.dirs:
		// Impossible filter (e.g. folders with Exts).
	case !f.dirs && f.kind == -2:
		// Unknown kind matches nothing.
	case len(toks) == 0 && f.dirs && !f.files:
		// Kind == "folders", empty query: use lazy top-dirs cache.
		res.Total = x.dirCount
		res.TotalSize = x.dirSize
		topDirs := x.getTopDirs()
		all = topDirs[:min(p.limit, len(topDirs))]
	case len(toks) == 0 && f.files && !f.dirs && f.kind == -1 && len(f.exts) == 0:
		// Unfiltered files, empty query (including Query{Types: true, Limit: 1}).
		res.Total = x.fileCount
		res.TotalSize = x.fileSize
		if p.limit == 1 {
			if x.hasMaxFile {
				all = []candidate{x.maxFile}
			}
		} else {
			topFiles := x.getTopFiles()
			all = topFiles[:min(p.limit, len(topFiles))]
		}
	case f.dirs && !f.files:
		// Kind == "folders" with text query: scan only x.folder.
		tp := top{limit: p.limit, bySize: p.bySize}
		var lowered []byte
		for idx, e := range x.folder {
			if idx&(1<<14-1) == 0 && ctx.Err() != nil {
				return Result{}, ctx.Err()
			}
			if e < 0 || x.parent[e] < 0 {
				continue
			}
			i := int(e)
			name := x.name(i)
			s := name
			if p.wide && x.info[i]&infoWide != 0 {
				lowered = appendLower(lowered[:0], name)
				s = lowered
			}
			score := 0
			if p.bySize {
				if !subseqAll(s, toks) {
					continue
				}
			} else {
				var ok bool
				if score, ok = matchAll(name, s, toks, nil); !ok {
					continue
				}
			}
			res.Total++
			res.TotalSize += x.size[i]
			tp.push(candidate{entry: e, score: int32(score), nameLen: int32(len(name)), size: x.size[i]})
		}
		all = tp.items
		slices.SortFunc(all, func(a, b candidate) int {
			if before(a, b, p.bySize) {
				return -1
			}
			return 1
		})
	default:
		useBuckets := false
		var buckets [][]int32
		if f.files && !f.dirs && (len(f.exts) > 0 || f.kind >= 0) {
			selected := x.matchingExts(f)
			bucketCount := 0
			for _, e := range selected {
				bucketCount += len(x.byExt[e])
			}
			if len(toks) == 0 || bucketCount <= n/4 {
				useBuckets = true
				buckets = make([][]int32, 0, len(selected))
				for _, e := range selected {
					buckets = append(buckets, x.byExt[e])
				}
			}
		}
		if useBuckets {
			tp := top{limit: p.limit, bySize: p.bySize}
			var lowered []byte
			checked := 0
			for _, b := range buckets {
				for _, e := range b {
					if checked&(1<<14-1) == 0 && ctx.Err() != nil {
						return Result{}, ctx.Err()
					}
					checked++
					i := int(e)
					score := 0
					if len(toks) > 0 {
						name := x.name(i)
						s := name
						if p.wide && x.info[i]&infoWide != 0 {
							lowered = appendLower(lowered[:0], name)
							s = lowered
						}
						if p.bySize {
							if !subseqAll(s, toks) {
								continue
							}
						} else {
							var ok bool
							if score, ok = matchAll(name, s, toks, nil); !ok {
								continue
							}
						}
					}
					res.Total++
					res.TotalSize += x.size[i]
					tp.push(candidate{entry: e, score: int32(score), nameLen: int32(x.nlen[i]), size: x.size[i]})
				}
			}
			all = tp.items
		} else {
			workers := runtime.GOMAXPROCS(0)
			if n < 1<<15 {
				workers = 1
			}
			type part struct {
				top   top
				total int
				size  int64
			}
			parts := make([]part, workers)
			chunk := (n + workers - 1) / workers
			var wg sync.WaitGroup
			for w := range workers {
				wg.Add(1)
				go func() {
					defer wg.Done()
					pt := &parts[w]
					pt.top = top{limit: p.limit, bySize: p.bySize}
					var lowered []byte
					for i, end := w*chunk, min(n, (w+1)*chunk); i < end; i++ {
						if i&(1<<14-1) == 0 && ctx.Err() != nil {
							return
						}
						info := x.info[i]
						if x.parent[i] < 0 {
							continue // the root itself
						}
						name := x.name(i)
						if !f.accept(info, name) {
							continue
						}
						score := 0
						if len(toks) > 0 {
							s := name
							if p.wide && info&infoWide != 0 {
								lowered = appendLower(lowered[:0], name)
								s = lowered
							}
							if p.bySize {
								if !subseqAll(s, toks) {
									continue
								}
							} else {
								var ok bool
								if score, ok = matchAll(name, s, toks, nil); !ok {
									continue
								}
							}
						}
						pt.total++
						pt.size += x.size[i]
						pt.top.push(candidate{entry: int32(i), score: int32(score), nameLen: int32(len(name)), size: x.size[i]})
					}
				}()
			}
			wg.Wait()
			if err := ctx.Err(); err != nil {
				return Result{}, err
			}
			for _, pt := range parts {
				res.Total += pt.total
				res.TotalSize += pt.size
				all = append(all, pt.top.items...)
			}
		}
		slices.SortFunc(all, func(a, b candidate) int {
			if before(a, b, p.bySize) {
				return -1
			}
			return 1
		})
		if len(all) > p.limit {
			all = all[:p.limit]
		}
	}

	res.Hits = make([]Hit, 0, len(all))
	paths := map[int32]string{}
	for _, c := range all {
		i := int(c.entry)
		name := x.name(i)
		h := Hit{Name: string(name), Size: x.size[i], Parent: int(x.parent[i])}
		if x.info[i]&infoDir != 0 {
			h.Dir, h.ID = true, int(x.id[i])
		}
		pp, ok := paths[x.parent[i]]
		if !ok {
			pp = path.Join(x.trail(h.Parent)...)
			paths[x.parent[i]] = pp
		}
		h.Path = pp
		if len(toks) > 0 {
			h.Match = matchPositions(name, toks)
		}
		res.Hits = append(res.Hits, h)
	}
	return res, nil
}

func appendLower(dst, name []byte) []byte {
	dst = dst[:0]
	for i := 0; i < len(name); {
		c := name[i]
		if c < utf8.RuneSelf {
			if c-'A' < 26 {
				c += 'a' - 'A'
			}
			dst = append(dst, c)
			i++
			continue
		}
		r, size := utf8.DecodeRune(name[i:])
		dst = utf8.AppendRune(dst, unicode.ToLower(r))
		i += size
	}
	return dst
}

// matchPositions returns the matched characters of name for the hit list, in code points.
func matchPositions(name []byte, toks []token) []int {
	s := name
	for _, t := range toks {
		if t.wide {
			if lower := bytes.ToLower(name); len(lower) == len(name) {
				s = lower
			} else {
				return nil // lower case changed the length, so offsets would not line up
			}
			break
		}
	}
	var pos []int
	if _, ok := matchAll(name, s, toks, &pos); !ok || len(pos) == 0 {
		return nil
	}
	slices.Sort(pos)
	pos = slices.Compact(pos)
	out := make([]int, 0, len(pos))
	r, j := 0, 0
	for i := 0; i < len(name) && j < len(pos); {
		_, w := utf8.DecodeRune(name[i:])
		for j < len(pos) && pos[j] < i+w {
			if pos[j] >= i {
				if len(out) == 0 || out[len(out)-1] != r {
					out = append(out, r)
				}
			}
			j++
		}
		i += w
		r++
	}
	return out
}
