package sdks

import (
	"context"

	"dagger.io/dagger/core"
)

type NodeSDK struct {
	BaseSDK
}

func (s *NodeSDK) Build(ctx context.Context, q *core.Query, container *core.Container, hostDirectory *core.Directory, opts BuildOpts) error {
	return buildWasmJS(ctx, q, container, hostDirectory, opts, "nodejs", "flipt-client-node")
}
