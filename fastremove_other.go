//go:build !windows

package main

import (
	"context"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"
)

// removeAllFast removes p and everything below it, or with keepRoot only what is inside p,
// without following links. The entries at p's top are removed several at a time. It returns
// how many of them could not be removed and the first error. freed is not used here.
func removeAllFast(ctx context.Context, p string, keepRoot bool, _ *atomic.Int64) (int, error) {
	if ctx.Err() != nil {
		return 0, ctx.Err()
	}
	if !keepRoot {
		info, err := os.Lstat(p)
		if errors.Is(err, fs.ErrNotExist) {
			return 0, nil
		}
		if err != nil || !info.IsDir() {
			return countFailed(removeAllChmod(p))
		}
	}
	entries, err := os.ReadDir(p)
	if err != nil {
		if keepRoot {
			return 1, err
		}
		return countFailed(removeAllChmod(p))
	}
	if keepRoot && len(entries) == 0 {
		return 0, nil
	}
	var (
		mu     sync.Mutex
		failed int
		first  error
		wg     sync.WaitGroup
	)
	sem := make(chan struct{}, 8)
	for _, e := range entries {
		if ctx.Err() != nil {
			break
		}
		sem <- struct{}{}
		wg.Go(func() {
			defer func() { <-sem }()
			if err := removeAllChmod(filepath.Join(p, e.Name())); err != nil {
				mu.Lock()
				failed++
				if first == nil {
					first = err
				}
				mu.Unlock()
			}
		})
	}
	wg.Wait()
	if ctx.Err() != nil {
		return failed, ctx.Err()
	}
	if keepRoot {
		return failed, first
	}
	// This also clears what a read-only p kept its entries from.
	return countFailed(removeAllChmod(p))
}

func countFailed(err error) (int, error) {
	if err != nil {
		return 1, err
	}
	return 0, nil
}

// removeAllChmod removes p and everything below it without following links. Folders that
// are read-only, as in Go's module cache, are made writable first.
func removeAllChmod(p string) error {
	err := os.RemoveAll(p)
	if err == nil {
		return nil
	}
	filepath.WalkDir(p, func(path string, d fs.DirEntry, err error) error {
		if err == nil && d.IsDir() {
			os.Chmod(path, 0o700)
		}
		return nil
	})
	return os.RemoveAll(p)
}
