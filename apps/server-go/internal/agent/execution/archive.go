package execution

import (
	"archive/tar"
	"context"

	"io"
	"os"

	"time"
)

type ctxReader struct {
	ctx context.Context
	r   io.Reader
}

func (r ctxReader) Read(p []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		return 0, err
	}
	return r.r.Read(p)
}

func (e *Executor) upload(ctx context.Context, id string) error {
	file, err := os.Open(e.options.SupervisorPath)
	if err != nil {
		return problem(503, "execution-supervisor", "执行二进制不可读取")
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil || !info.Mode().IsRegular() || info.Size() > 256<<20 {
		return problem(503, "execution-supervisor", "执行二进制无效或过大")
	}
	var signature [4]byte
	if _, err = file.ReadAt(signature[:], 0); err != nil || string(signature[:]) != "\x7fELF" {
		return problem(503, "execution-supervisor", "执行二进制必须为 Linux ELF 文件")
	}
	reader, writer := io.Pipe()
	completed := make(chan error, 1)
	go func() {
		tw := tar.NewWriter(writer)
		fail := func(err error) { _ = writer.CloseWithError(err); completed <- err }
		if err := tw.WriteHeader(&tar.Header{Name: "elysian", Mode: 0755, Typeflag: tar.TypeDir, Uid: 65532, Gid: 65532}); err != nil {
			fail(err)
			return
		}
		if err := tw.WriteHeader(&tar.Header{Name: "elysian/supervisor", Mode: 0555, Size: info.Size(), Typeflag: tar.TypeReg, Uid: 65532, Gid: 65532}); err != nil {
			fail(err)
			return
		}
		if _, err := io.CopyN(tw, ctxReader{ctx, file}, info.Size()); err != nil {
			fail(err)
			return
		}
		if err := tw.Close(); err != nil {
			fail(err)
			return
		}
		_ = writer.Close()
		completed <- nil
	}()
	uploadCtx, cancel := context.WithTimeout(ctx, 60*time.Second)
	defer cancel()
	resp, callErr := e.request(uploadCtx, "PUT", "/containers/"+id+"/archive?path=/bundle", reader, "application/x-tar")
	_ = reader.CloseWithError(callErr)
	buildErr := <-completed
	if callErr != nil {
		if buildErr != nil {
			return buildErr
		}
		return callErr
	}
	defer resp.Body.Close()
	if buildErr != nil {
		return buildErr
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return engineError()
	}
	return nil
}
