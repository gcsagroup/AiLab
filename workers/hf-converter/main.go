// Build with build.ps1, which prepares the pinned converter with F32 support.
package main

import (
	"fmt"
	"io/fs"
	"os"

	convert "ailab/hf-converter/internal/ollamaconvert"
)

func run() error {
	if len(os.Args) != 3 && len(os.Args) != 4 {
		return fmt.Errorf("expected a Safetensors directory, a new GGUF output file and optionally F16 or F32")
	}
	if len(os.Args) == 4 {
		switch os.Args[3] {
		case "F16":
		case "F32":
			convert.ModelWeightKind = 0
		default:
			return fmt.Errorf("unsupported intermediate precision %q", os.Args[3])
		}
	}
	root, err := os.OpenRoot(os.Args[1])
	if err != nil {
		return err
	}
	defer root.Close()
	files, err := fs.Glob(root.FS(), "*.safetensors")
	if err != nil || len(files) == 0 {
		return fmt.Errorf("no Safetensors weights found")
	}
	out, err := os.OpenFile(os.Args[2], os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	err = convert.ConvertModel(root.FS(), out)
	closeErr := out.Close()
	if err != nil {
		return err
	}
	return closeErr
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
