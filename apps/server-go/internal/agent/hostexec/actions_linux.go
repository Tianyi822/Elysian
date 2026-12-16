package hostexec

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"

	"elysian/server/internal/atomicfile"
	"elysian/server/internal/shared"
)

var ErrUnconfirmed = errors.New("终端变更结果未确认，需核实后再操作")

func runFixed(ctx context.Context, argv []string, out *process) error {
	cmd, _, cancel := shared.SystemCommand(ctx, argv[0], argv[1:]...)
	defer cancel()
	cmd.Env = environment
	cmd.Stdout, cmd.Stderr = out, out
	return cmd.Run()
}

func bindUnit(ctx context.Context, p *Plan) error {
	out := &process{}
	if err := runFixed(ctx, []string{"/usr/bin/systemctl", "show", "--all", "--no-pager", "--property=Id,FragmentPath,NeedDaemonReload,DropInPaths,ActiveState", p.Target}, out); err != nil {
		return err
	}
	data := out.buf.String()
	if out.truncated || !strings.Contains(data, "Id="+p.Target+"\n") || !strings.Contains(data, "NeedDaemonReload=no") || !strings.Contains(data, "DropInPaths=\n") {
		return errScope
	}
	for line := range strings.SplitSeq(data, "\n") {
		if path, ok := strings.CutPrefix(line, "FragmentPath="); ok && path != "" {
			id, err := fileIdentity(path)
			if err != nil {
				return err
			}
			p.Identity += "\n" + data + id
			p.Impact += "。服务单元 " + path + "，操作可能影响关联服务"
			return nil
		}
	}
	return errScope
}

var packageVersion = regexp.MustCompile("^(jq|tree|htop|curl|rsync)=[0-9][0-9A-Za-z.:+~-]*$")

func packagePlan(p Plan) (Plan, error) {
	if p.Background || len(p.Argv) != 3 || p.Argv[1] != "install" || !packageVersion.MatchString(p.Argv[2]) {
		return p, errors.New("须指定已登记的软件包及精确版本，仅允许无额外依赖变更的安装")
	}
	p.Action, p.User, p.Target, p.ReadOnly = "package", "root", p.Argv[2], false
	p.Argv = []string{"/usr/bin/apt-get", "-o", "APT::Get::AllowUnauthenticated=false", "download", p.Target}
	return p, nil
}

// Only a single new package is eligible. Resolve against the system's signed
// indexes, reject additional installs, upgrades and removals.
func bindPackage(ctx context.Context, p *Plan) error {
	name, version, _ := strings.Cut(p.Target, "=")
	policy := &process{}
	if err := runFixed(ctx, []string{"/usr/bin/apt-cache", "-o", "Dir::Cache::pkgcache=", "-o", "Dir::Cache::srcpkgcache=", "policy", name}, policy); err != nil {
		return err
	}
	source := policy.buf.String()
	if !strings.Contains(source, "Installed: (none)\n") || !strings.Contains(source, "Candidate: "+version+"\n") {
		return errScope
	}
	if policy.truncated || !strings.Contains(source, " Packages\n") {
		return errScope
	}
	for line := range strings.SplitSeq(source, "\n") {
		if strings.HasSuffix(line, " Packages") {
			fields := strings.Fields(line)
			if len(fields) < 2 || !trustedArchive.MatchString(fields[1]) {
				return errScope
			}
		}
	}
	out := &process{}
	args := []string{p.Argv[0], "--simulate", "-o", "Dir::Cache::pkgcache=", "-o", "Dir::Cache::srcpkgcache=", "--no-install-recommends", "--no-remove", "--no-upgrade", "install", p.Target}
	if err := runFixed(ctx, args, out); err != nil {
		return err
	}
	plan := out.buf.String()
	if out.truncated || !strings.Contains(plan, "0 upgraded, 1 newly installed, 0 to remove") || strings.Count(plan, "\nInst ") != 1 || !strings.Contains(plan, "Inst "+name+" ("+version+" ") || strings.Count(plan, "\nConf ") != 1 {
		return errScope
	}
	meta := &process{}
	if err := runFixed(ctx, []string{"/usr/bin/apt-cache", "-o", "Dir::Cache::pkgcache=", "-o", "Dir::Cache::srcpkgcache=", "show", p.Target}, meta); err != nil {
		return err
	}
	if meta.truncated {
		return errScope
	}
	for line := range strings.SplitSeq(meta.buf.String(), "\n") {
		if digest, ok := strings.CutPrefix(line, "SHA256: "); ok {
			b, err := hex.DecodeString(digest)
			if err != nil || len(b) != sha256.Size || p.PackageSHA256 != "" {
				return errScope
			}
			p.PackageSHA256 = digest
		}
	}
	if p.PackageSHA256 == "" {
		return errScope
	}
	state, err := fileIdentity("/var/lib/dpkg/status")
	if err != nil {
		return err
	}
	installer, err := fileIdentity("/usr/bin/dpkg")
	if err != nil {
		return err
	}
	p.Identity += "\n" + installer + "\n" + source + "\n" + state
	p.Impact = "软件源与候选版本\n" + source + "\n依赖变更预演\n" + plan +
		"\n下载后核对 SHA256 " + p.PackageSHA256 + "，通过后执行 /usr/bin/dpkg --refuse-downgrade --install <已核实的单个归档>。软件包维护脚本和触发器将以 root 权限运行。"
	return nil
}

var trustedArchive = regexp.MustCompile("^https?://(deb[.]debian[.]org|security[.]debian[.]org|archive[.]ubuntu[.]com|security[.]ubuntu[.]com|ports[.]ubuntu[.]com)/")

// Download a single authenticated archive. Do not let a second dependency
// resolution expand the approved set between simulation and installation.
func installPackage(ctx context.Context, p Plan, out *process, revalidate func() error) error {
	dir, err := os.MkdirTemp("", "ely-package-*")
	if err != nil {
		return err
	}
	defer os.RemoveAll(dir)
	cmd := shared.SystemCommandContext(ctx, p.Argv[0], p.Argv[1:]...)
	cmd.Dir, cmd.Env, cmd.Stdout, cmd.Stderr = dir, environment, out, out
	if err := cmd.Run(); err != nil {
		return err
	}
	files, err := filepath.Glob(filepath.Join(dir, "*.deb"))
	if err != nil || len(files) != 1 {
		return errScope
	}
	f, err := os.Open(files[0])
	if err != nil {
		return err
	}
	defer f.Close()
	hash := sha256.New()
	if _, err := io.Copy(hash, f); err != nil {
		return err
	}
	actual, err := prepareRequest(ctx, p.Request)
	if err != nil || actual.Digest != p.Digest || hex.EncodeToString(hash.Sum(nil)) != p.PackageSHA256 {
		return errScope
	}
	if err := revalidate(); err != nil {
		return errors.Join(errScope, err)
	}
	return runFixed(ctx, []string{"/usr/bin/dpkg", "--refuse-downgrade", "--install", files[0]}, out)
}

func pinDirectory(path, id string) (*os.File, string, error) {
	d, err := os.OpenFile(filepath.Dir(path), os.O_RDONLY|syscall.O_DIRECTORY|syscall.O_NOFOLLOW, 0)
	if err != nil {
		return nil, "", err
	}
	info, err := d.Stat()
	if err != nil {
		d.Close()
		return nil, "", err
	}
	current, err := trustedDirectory(info)
	if err != nil || current != id {
		d.Close()
		return nil, "", errScope
	}
	return d, fmt.Sprintf("/proc/self/fd/%d/%s", d.Fd(), filepath.Base(path)), nil
}

func publishOutput(p Plan, data []byte, revalidate func() error) error {
	dir, path, err := pinDirectory(p.OutputFile, p.Directory)
	if err != nil {
		return err
	}
	defer dir.Close()
	if err := revalidate(); err != nil {
		return err
	}
	return createOutput(path, data)
}

func (s *Service) perform(ctx context.Context, p Plan, out *process, revalidate func() error) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	switch p.Action {
	case "replace", "chmod":
		dir, path, err := pinDirectory(p.Target, p.Directory)
		if err != nil {
			return err
		}
		defer dir.Close()
		if p.Identity == "new" {
			return createOutput(path, []byte(p.After))
		}
		file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
		if err != nil {
			return err
		}
		defer file.Close()
		info, err := file.Stat()
		if err != nil {
			return err
		}
		id, err := trustedFile(info)
		if err != nil || id != p.Identity || info.Sys().(*syscall.Stat_t).Nlink != 1 {
			return errScope
		}
		if p.Action == "replace" {
			if err := atomicfile.WriteFile(path, []byte(p.After), atomicfile.WriteOptions{DirSync: true}); err != nil {
				return err
			}
			if p.Target == "/etc/motd" {
				if err := os.Chmod(path, 0644); err != nil {
					return err
				}
			}
			data, err := os.ReadFile(path)
			if err != nil || string(data) != p.After {
				return errors.New("内容回读未确认")
			}
			return nil
		}
		mode, err := strconv.ParseUint(p.After, 8, 32)
		if err != nil {
			return err
		}

		if err := file.Chmod(os.FileMode(mode)); err != nil {
			return err
		}
		info, err = file.Stat()
		if err != nil || info.Mode().Perm() != os.FileMode(mode) {
			return errors.New("权限回读未确认")
		}
		return nil
	case "service":
		if err := runFixed(ctx, p.Argv, out); err != nil {
			return err
		}
		status := &process{}
		if err := runFixed(ctx, []string{"/usr/bin/systemctl", "show", "--value", "--property=ActiveState", p.Target}, status); err != nil {
			return err
		}
		want := "active"
		if p.Argv[1] == "stop" {
			want = "inactive"
		}
		if strings.TrimSpace(status.buf.String()) != want {
			return errors.New("服务状态未确认")
		}
		return nil
	case "package":
		if err := installPackage(ctx, p, out, revalidate); err != nil {
			return err
		}
		status := &process{}
		name, version, _ := strings.Cut(p.Target, "=")
		if err := runFixed(ctx, []string{"/usr/bin/dpkg-query", "-W", "-f=${Status} ${Version}", name}, status); err != nil {
			return err
		}
		if status.buf.String() != "install ok installed "+version {
			return errors.New("软件安装版本未确认")
		}
		return nil
	case "service-status", "host-query":
		if s.cred == nil {
			return errScope
		}
		cmd := shared.SystemCommandContext(ctx, p.Argv[0], p.Argv[1:]...)
		cmd.Dir, cmd.Env, cmd.Stdout, cmd.Stderr = "/", environment, out, out
		cmd.SysProcAttr.Credential = s.cred
		return cmd.Run()
	}
	return errScope
}

// Publish completed output only. Link is atomic and never replaces an existing name.
func createOutput(path string, data []byte) error {
	f, err := os.CreateTemp(filepath.Dir(path), ".host-output-*")
	if err != nil {
		return err
	}
	defer os.Remove(f.Name())
	_, err = f.Write(data)
	if err == nil {
		err = f.Sync()
	}
	if closeErr := f.Close(); err == nil {
		err = closeErr
	}
	if err != nil {
		return err
	}
	return os.Link(f.Name(), path)
}
