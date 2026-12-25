package main

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// Tests leave files in the checkout, and change some. In a new clone, which is what they are written
// for, nobody finds that. So before they run a copy is made, for those that run them again.

// copied is a copy of a checkout.
type copied struct {
	dir string
	// found is what there was, by the paths in it.
	found map[string]entry
	// digests are those of the files.
	digests map[string][sha256.Size]byte
}

// entry is what can be seen of a file, a directory or a link without reading it.
type entry struct {
	mode          fs.FileMode
	size, changed int64
	link          string
}

// look calls found for all that is in a directory, with its path in there. What this user may not
// read is left out, as tests cannot use it either, and what is not there any more.
func look(root string, found func(name string, info fs.FileInfo) error) error {
	return filepath.WalkDir(root, func(path string, item fs.DirEntry, err error) error {
		var info fs.FileInfo
		if err == nil {
			info, err = item.Info()
		}
		if path == root {
			return err
		}
		if err != nil {
			return unlessHidden(err)
		}
		name, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		return found(name, info)
	})
}

// unlessHidden is the error unless it says that there is nothing to be seen.
func unlessHidden(err error) error {
	if errors.Is(err, fs.ErrPermission) || errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	return err
}

func entryOf(path string, info fs.FileInfo) entry {
	e := entry{mode: info.Mode()}
	switch {
	case e.mode.IsRegular():
		e.size, e.changed = info.Size(), info.ModTime().UnixNano()
	case e.mode&fs.ModeSymlink != 0:
		e.link, _ = os.Readlink(path)
	}
	return e
}

// copyOf copies a checkout to an empty directory. With shared, both have the same repository of
// git's, which can be big.
func copyOf(ctx context.Context, from, to string, shared bool) (*copied, error) {
	from, err := filepath.EvalSymlinks(from)
	if err != nil {
		return nil, err
	}
	above, err := os.Stat(from)
	if err != nil {
		return nil, err
	}
	c := &copied{dir: to, found: map[string]entry{}, digests: map[string][sha256.Size]byte{}}
	// Nothing could be written into some of them.
	dirs := map[string]fs.FileInfo{".": above}
	err = look(from, func(name string, info fs.FileInfo) error {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		source, target := filepath.Join(from, name), filepath.Join(to, name)
		if shared && name == ".git" && info.IsDir() {
			if err := os.WriteFile(target, []byte("gitdir: "+source+"\n"), 0o600); err != nil {
				return err
			}
			return fs.SkipDir
		}
		e := entryOf(source, info)
		c.found[name] = e
		switch {
		case e.mode.IsDir():
			dirs[name] = info
			return os.Mkdir(target, 0o700)
		case e.link != "":
			return os.Symlink(e.link, target)
		case e.mode.IsRegular():
			return c.file(name, source, target, info)
		}
		// Nobody can copy a socket, and there are none in a commit.
		return nil
	})
	if err != nil {
		return nil, err
	}
	for _, name := range slices.Backward(slices.Sorted(maps.Keys(dirs))) {
		if err := like(filepath.Join(to, name), dirs[name]); err != nil {
			return nil, err
		}
	}
	return c, nil
}

// like gives a copy the mode and the time of the original.
func like(path string, info fs.FileInfo) error {
	if err := os.Chtimes(path, info.ModTime(), info.ModTime()); err != nil {
		return err
	}
	return os.Chmod(path, info.Mode())
}

func (c *copied) file(name, source, target string, info fs.FileInfo) error {
	in, err := os.Open(source)
	if err != nil {
		return unlessHidden(err)
	}
	defer in.Close()
	out, err := os.OpenFile(target, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
	if err != nil {
		return err
	}
	digest := sha256.New()
	_, err = io.Copy(io.MultiWriter(out, digest), in)
	c.digests[name] = [sha256.Size]byte(digest.Sum(nil))
	if err = errors.Join(err, out.Close()); err != nil {
		return err
	}
	return like(target, info)
}

// changes are the paths in a checkout of what is no longer as it was when it was copied, as far as
// can be seen without reading.
func (c *copied) changes(root string) (names []string, err error) {
	if root, err = filepath.EvalSymlinks(root); err != nil {
		return nil, err
	}
	gone := maps.Clone(c.found)
	err = look(root, func(name string, info fs.FileInfo) error {
		before, wasThere := c.found[name]
		if name == ".git" && info.IsDir() && !wasThere {
			return fs.SkipDir
		}
		delete(gone, name)
		if before != entryOf(filepath.Join(root, name), info) {
			names = append(names, name)
		}
		return nil
	})
	names = slices.AppendSeq(names, maps.Keys(gone))
	slices.Sort(names)
	return names, err
}

// takesPlaceOf puts the copy in the place of the checkout, so that nothing has to be built again for
// another path. back puts that back, with all that the tests have done to it: whoever sees to it that
// they change no tests looks there.
func (c *copied) takesPlaceOf(root string) (back func() error, err error) {
	used, err := newDir(filepath.Dir(root))
	if err != nil {
		return nil, err
	}
	if err := errors.Join(os.Remove(used), os.Rename(root, used)); err != nil {
		return nil, err
	}
	if err := os.Rename(c.dir, root); err != nil {
		return nil, errors.Join(err, os.Rename(used, root))
	}
	return func() error {
		err := c.passOn(root, used)
		return errors.Join(err, os.Rename(root, c.dir), os.Rename(used, root))
	}, nil
}

// passOn has files that were changed in one checkout be changed in the other, too, if they are not.
func (c *copied) passOn(from, to string) error {
	for name, digest := range c.digests {
		source, target := filepath.Join(from, name), filepath.Join(to, name)
		if isFile(source, digest) || !isFile(target, digest) {
			continue
		}
		if err := errors.Join(os.Chmod(filepath.Dir(target), 0o700), os.Remove(target)); err != nil {
			return err
		}
		// Whatever is there now, or nothing.
		_ = os.Rename(source, target)
	}
	return nil
}

func isFile(path string, digest [sha256.Size]byte) bool {
	if info, err := os.Lstat(path); err != nil || !info.Mode().IsRegular() {
		return false
	}
	text, err := os.ReadFile(path)
	return err == nil && sha256.Sum256(text) == digest
}

// renewed gives the tests new directories of their own. It returns their environment with these.
func (s *suite) renewed() ([]string, error) {
	private := filepath.Dir(s.temp)
	old, err := newDir(s.temp)
	if err != nil {
		return nil, err
	}
	// The paths of sockets in there must not be longer than before.
	env := slices.Clone(s.env)
	for _, variable := range []string{"GOTMPDIR", "HOME", "TMPDIR"} {
		dir := lookup(env, variable)
		if variable == "GOTMPDIR" {
			dir = s.testing()
		}
		inside, err := filepath.Rel(private, dir)
		if err != nil || !filepath.IsLocal(inside) || inside == "." {
			// It is not for these tests alone.
			if variable == "HOME" {
				continue // Whoever has set it for them has something in there.
			}
			dir = filepath.Join(s.temp, "u")
			env = append(env, variable+"="+dir)
		} else if err := errors.Join(os.Chmod(dir, 0o700),
			os.Rename(dir, filepath.Join(old, variable))); err != nil {
			return nil, err
		}
		if err := os.Mkdir(dir, 0o700); err != nil {
			return nil, err
		}
		if variable == "HOME" {
			if err := noAccounts(dir); err != nil {
				return nil, err
			}
		}
	}
	return env, nil
}

// noAccounts makes a home directory one in which the go command keeps no accounts of its use, which
// it would do after its end.
func noAccounts(home string) error {
	dir := filepath.Join(home, filepath.FromSlash(".config/go/telemetry"))
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	return os.WriteFile(filepath.Join(dir, "mode"), []byte("off"), 0o600)
}

// endLeftovers ends what tests have started and left behind: it could write on, or keep a port.
// Nobody else has their directory in the environment.
func (s *suite) endLeftovers() {
	mark := "GOTMPDIR=" + s.testing()
	// One can be missed while it is just being started.
	for range 100 {
		found := false
		processes, _ := filepath.Glob("/proc/[0-9]*")
		for _, dir := range processes {
			id, err := strconv.Atoi(filepath.Base(dir))
			if err != nil {
				continue
			}
			p := program{id: id, begun: begun(id)}
			text, err := os.ReadFile(filepath.Join(dir, "environ"))
			if err == nil && p.begun != "" && slices.Contains(strings.Split(string(text), "\x00"), mark) {
				p.signal(syscall.SIGKILL)
				found = true
			}
		}
		if !found {
			return
		}
		time.Sleep(time.Millisecond)
	}
	fmt.Fprintln(s.log, "Some processes that the tests have started could not be ended.")
}
