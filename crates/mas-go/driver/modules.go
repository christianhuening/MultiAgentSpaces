package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
)

// missing is a version of a module that is not on this machine.
type missing struct {
	module, version string
	// reason is why it cannot be downloaded, once that was tried.
	reason string
}

func (m missing) String() string { return m.module + " " + m.version }

const (
	// noSuchVersion is the reason if whoever has the module says so.
	noSuchVersion = "no-such-version"
	// unavailable is any other. The version may well exist.
	unavailable = "unavailable"

	// mostLookedUp bounds how many versions are asked for by name.
	mostLookedUp = 50
)

// lacking is the error if something cannot be told without modules that are not on this machine.
type lacking struct {
	// what needs them.
	what    string
	modules []missing
	// hint is what else there is to say.
	hint string
}

func (l *lacking) Error() string {
	const most = 5
	var names []string
	for _, m := range l.modules[:min(most, len(l.modules))] {
		names = append(names, m.String())
	}
	text := l.what + " needs a module that " + notDownloaded
	if len(names) > 0 {
		text += ": " + strings.Join(names, ", ")
	}
	if more := len(l.modules) - most; more > 0 {
		text += fmt.Sprintf(" and %d more", more)
	}
	text += ". Whoever runs this needs access to it, and for a private one GOPRIVATE"
	if l.hint != "" {
		text += ". " + l.hint
	}
	return text
}

// tellMissing reports what a test cannot be told for lack of, if that is the error, and returns
// the error.
func tellMissing(r reporter, test string, err error) error {
	var l *lacking
	if errors.As(err, &l) {
		r.missing(test, l.modules)
	}
	return err
}

// ---- what the go command says of modules

// Paths of modules and versions, as strict as they are. What surrounds them can have secrets, such
// as the address of a proxy.
const (
	modulePath    = `([A-Za-z0-9][-A-Za-z0-9._~]{0,100}(?:/[-A-Za-z0-9._~]{1,100}){0,10})`
	moduleVersion = `(v[0-9]{1,18}\.[0-9]{1,18}\.[0-9]{1,18}[-+.0-9A-Za-z]{0,100})`
)

var (
	moduleAt    = regexp.MustCompile(`(?m)(?:^|[\s(])` + modulePath + `@` + moduleVersion)
	downloading = regexp.MustCompile(`(?m)^go: downloading ` + modulePath + ` ` + moduleVersion + `$`)
)

// complainedOf are the versions that a complaint is about.
func complainedOf(output string) (found []missing) {
	for _, at := range moduleAt.FindAllStringSubmatchIndex(output, -1) {
		// Not a file in one, nor one that another takes the place of.
		if after := output[at[1]:]; !strings.HasPrefix(after, ":") && !strings.HasPrefix(after, "): ") {
			continue
		}
		m := missing{module: output[at[2]:at[3]], version: output[at[4]:at[5]]}
		if !slices.Contains(found, m) {
			found = append(found, m)
		}
	}
	return found
}

// toDownload are the versions that a go command says it is downloading.
func toDownload(output string) (found []missing) {
	for _, m := range downloading.FindAllStringSubmatch(output, -1) {
		found = append(found, missing{module: m[1], version: m[2]})
	}
	return found
}

// notHere are the versions that a go command wanted to download, but must not.
func notHere(output string) (found []missing) {
	for line := range strings.Lines(output) {
		if strings.Contains(line, noLookup) {
			found = append(found, complainedOf(line)...)
		}
	}
	found = append(found, toDownload(output)...)
	slices.SortFunc(found, func(a, b missing) int { return strings.Compare(a.String(), b.String()) })
	return slices.Compact(found)
}

// ---- downloading

// fetch downloads what the tests will need, as far as it can, and logs what it cannot. What
// is missing in the end is noticed when it is needed. The copy of go.mod that this completes
// must not be used for the tests, so that a go.mod that lacks something is noticed as well.
//
// Each version that cannot be had is given to found with the reason, if there is a found.
func (s *suite) fetch(found func(missing)) {
	for _, off := range []bool{false, true} {
		flags, err := s.buildFlags(off)
		if err != nil {
			fmt.Fprintln(s.log, err)
		}
		s.download(append(flags, "-test"), found)
	}
}

func (s *suite) download(flags []string, found func(missing)) {
	args := []string{"list", "-e", "-deps", "-f={{with .Error}}{{.}}{{end}}"}
	cmd := s.downloading(append(append(args, flags...), "./...")...)
	var said bytes.Buffer
	cmd.Stdout = io.MultiWriter(s.log, &said)
	cmd.Stderr = cmd.Stdout
	if err := cmd.Run(); err != nil {
		fmt.Fprintln(s.log, "go list:", err)
	}
	s.lookUp(said.String(), found)
}

// fetchAlone downloads what the module and its tests need without the provider's checkout.
func (s *suite) fetchAlone(found func(missing)) {
	if s.replaced {
		s.download(append(s.tags(), "-test"), found)
	}
	if s.hasVendor() {
		said, err := s.vendor(s.downloading)
		if err != nil {
			said = err.Error()
		}
		if said != "" {
			fmt.Fprintln(s.log, said)
			s.lookUp(said, found)
		}
	}
}

// lookUp finds out why versions that somebody complained of cannot be had, each once.
func (s *suite) lookUp(said string, found func(missing)) {
	if found == nil || strings.TrimSpace(downloading.ReplaceAllString(said, "")) == "" {
		return
	}
	// Not every complaint names what it is about. But it was to be downloaded just before.
	complained := complainedOf(said)
	var all []missing
	for _, m := range merged(complained, toDownload(said)) {
		if !s.lookedUp[m] && len(s.lookedUp) < mostLookedUp {
			s.lookedUp[m] = true
			all = append(all, m)
		}
	}
	if len(all) == 0 {
		return
	}
	args := []string{"mod", "download", "-json"}
	for _, m := range all {
		args = append(args, m.module+"@"+m.version)
	}
	// This says it of each of them. It fails if one cannot be had.
	out, _ := s.elsewhere(s.downloading(args...)).Output()
	for decoder := json.NewDecoder(bytes.NewReader(out)); ; {
		var one struct{ Path, Version, Error string }
		if decoder.Decode(&one) != nil {
			return
		}
		m := missing{module: one.Path, version: one.Version}
		if one.Error == "" || !slices.Contains(all, m) {
			continue
		}
		// It is there, but the public database of checksums does not know it, or cannot be asked.
		// With go.sum nobody has to ask.
		unknown := strings.Contains(one.Error, "verifying ")
		if unknown && !slices.Contains(complained, m) {
			continue
		}
		m.reason = unavailable
		if !unknown && s.doesNotExist(m, one.Error) {
			m.reason = noSuchVersion
		}
		fmt.Fprintf(s.log, "%s: %s\n", m, map[string]string{
			noSuchVersion: "the version does not exist, as far as the module proxy or repository says",
			unavailable:   "it cannot be downloaded",
		}[m.reason])
		found(m)
	}
}

// Texts about versions that do not exist, by whoever has seen the others.
var notAVersion = []string{"unknown revision", "no matching versions", "invalid pseudo-version",
	"module path must match major version"}

// notThere matches what a proxy says of what it does not have, or does not show to everybody.
var notThere = regexp.MustCompile(`: (?:404|410) |reading file:.*: no such file or directory`)

// doesNotExist says whether an error about a version is that there is none.
func (s *suite) doesNotExist(m missing, why string) bool {
	if strings.Contains(why, "exit status ") {
		return false // A program like git has failed, on this machine or behind the proxy.
	}
	is := func(text string) bool { return strings.Contains(why, text) }
	if slices.ContainsFunc(notAVersion, is) {
		return true
	}
	if !notThere.MatchString(why) {
		return false
	}
	// Private modules look like that to everybody else. So see whether there is another version.
	latest, err := s.elsewhere(s.downloading("list", "-m", "-f={{.Version}}", m.module+"@latest")).Output()
	version := strings.TrimSpace(string(latest))
	return err == nil && version != "" && version != m.version
}

// ---- go.work

// workspaceModule is another module of a workspace that the module belongs to.
type workspaceModule struct {
	// path is that of the module, dir its directory seen from the one under test.
	path, dir string
}

// workspaceModules are the others in the go.work that whoever works in the module's directory has
// the go command use. Nobody notices there what go.mod lacks.
func (s *suite) workspaceModules() (found []workspaceModule) {
	// None is something else than not looked for.
	found = []workspaceModule{}
	for dir := s.module; ; dir = filepath.Dir(dir) {
		file := filepath.Join(dir, "go.work")
		if info, err := os.Stat(file); err != nil || !info.Mode().IsRegular() {
			if dir == s.root || dir == filepath.Dir(dir) {
				return found
			}
			continue
		}
		var work struct{ Use []struct{ DiskPath string } }
		out, err := output(s.elsewhere(s.goCommand("work", "edit", "-json", file)))
		if err != nil || json.Unmarshal(out, &work) != nil {
			return found
		}
		belongs := false
		for _, use := range work.Use {
			used := filepath.FromSlash(use.DiskPath)
			if !filepath.IsAbs(used) {
				used = filepath.Join(dir, used)
			}
			if same(used, s.module) {
				belongs = true
				continue
			}
			where, err := filepath.Rel(s.module, used)
			if err != nil {
				continue
			}
			if !strings.HasPrefix(where, "..") {
				where = "." + string(filepath.Separator) + where
			}
			mod, err := s.readGoMod(filepath.Join(used, "go.mod"), "go.mod")
			if err == nil && mod.Module.Path != "" {
				found = append(found, workspaceModule{mod.Module.Path, filepath.ToSlash(where)})
			}
		}
		if !belongs {
			return []workspaceModule{}
		}
		return found
	}
}

// lacksSomething matches messages about modules or packages that go.mod does not lead to.
var lacksSomething = regexp.MustCompile("missing go.sum entry|no required module provides package|" +
	"cannot find module providing package|" + noLookup + "|" + notInGoMod + "|" + notDownloaded)

// hint is what to say besides about messages, if it is a workspace that hides what is wrong.
func (s *suite) hint(messages string) string {
	if !lacksSomething.MatchString(messages) {
		return ""
	}
	if s.workspace == nil {
		s.workspace = s.workspaceModules()
	}
	var needed []string
	for _, m := range s.workspace {
		if regexp.MustCompile(regexp.QuoteMeta(m.path) + `(?:[^-A-Za-z0-9._~]|$)`).MatchString(messages) {
			needed = append(needed, "\"replace "+m.path+" => "+m.dir+"\"")
		}
	}
	if len(needed) == 0 {
		return ""
	}
	return "go.work is not used here, as others who use this module have none. go.mod needs a line " +
		strings.Join(needed, " and a line ")
}

// explain bounds a text for people, and adds what there is to say about it.
func (s *suite) explain(text string) string {
	hint := s.hint(text)
	if text = shorten(text); hint != "" {
		text += "\n" + hint
	}
	return text
}
