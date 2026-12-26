package sdks

import (
	"context"

	"dagger.io/dagger/core"
)

type JsSDK struct {
	BaseSDK
}

func (s *JsSDK) Build(ctx context.Context, q *core.Query, container *core.Container, hostDirectory *core.Directory, opts BuildOpts) error {
	return buildWasmJS(ctx, q, container, hostDirectory, opts, "web", "flipt-client-js")
}
