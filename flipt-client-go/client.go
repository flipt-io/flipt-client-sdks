package flipt

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	neturl "net/url"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	_ "embed"

	"github.com/tetratelabs/wazero"
	"github.com/tetratelabs/wazero/api"
	"github.com/tetratelabs/wazero/imports/wasi_snapshot_preview1"
	"golang.org/x/net/http2"
)

//go:embed ext/flipt_engine_wasm.wasm
var wasm []byte

const (
	defaultEnvironment  = "default"
	defaultNamespace    = "default"
	statusSuccess       = "success"
	maxStreamBufferSize = 1 << 20

	fInitializeEngine = "initialize_engine"
	fAllocate         = "allocate"
	fDeallocate       = "deallocate"
	fSnapshot         = "snapshot"
	fSeedSnapshot     = "seed_snapshot"
	fGetSnapshot      = "get_snapshot"
	fEvaluateVariant  = "evaluate_variant"
	fEvaluateBoolean  = "evaluate_boolean"
	fEvaluateBatch    = "evaluate_batch"
	fListFlags        = "list_flags"
	fDestroyEngine    = "destroy_engine"

	// API paths
	snapshotPath  = "/internal/v1/evaluation/snapshot/namespace/%s"
	streamingPath = "/client/v2/environments/%s/namespaces/%s/stream"
)

// Client wraps the functionality of evaluating Flipt feature flags.
type Client struct {
	runtime wazero.Runtime
	mod     api.Module
	mu      sync.RWMutex

	engine uint32
	err    error
	// closed is set under mu once the engine is destroyed.
	closed bool

	updates *stateUpdates

	cfg  config
	etag string

	wg     sync.WaitGroup
	cancel context.CancelFunc

	errChan      chan error
	snapshotChan chan snapshot

	closeOnce sync.Once

	exportedFuncs map[string]api.Function
}

// NewClient constructs a Client and performs an initial fetch of flag state.
func NewClient(ctx context.Context, opts ...Option) (_ *Client, err error) {
	cfg := config{
		Environment:    defaultEnvironment,
		Namespace:      defaultNamespace,
		URL:            "http://localhost:8080",
		UpdateInterval: 2 * time.Minute,
		FetchMode:      FetchModePolling,
		ErrorStrategy:  ErrorStrategyFail,
		HTTPClient:     defaultHTTPClient,
	}

	for _, opt := range opts {
		opt(&cfg)
	}

	if err := cfg.validate(); err != nil {
		return nil, fmt.Errorf("failed to validate configuration: %w", err)
	}

	runtime := wazero.NewRuntime(ctx)

	defer func() {
		if err != nil {
			_ = runtime.Close(ctx)
		}
	}()

	_, err = wasi_snapshot_preview1.Instantiate(ctx, runtime)
	if err != nil {
		return nil, fmt.Errorf("failed to instantiate WASI: %w", err)
	}

	compiled, err := runtime.CompileModule(ctx, wasm)
	if err != nil {
		return nil, fmt.Errorf("failed to compile and load evaluation engine: %w", err)
	}

	mod, err := runtime.InstantiateModule(ctx, compiled, wazero.NewModuleConfig().WithName("flipt_engine"))
	if err != nil {
		return nil, fmt.Errorf("can't instantiate Wasm module: %w", err)
	}

	ctx, cancel := context.WithCancel(ctx)

	c := &Client{
		runtime: runtime,
		mod:     mod,

		cfg: cfg,

		cancel:       cancel,
		errChan:      make(chan error, 1),
		snapshotChan: make(chan snapshot, 1),
		updates:      newStateUpdates(),
	}

	var (
		initializeEngine = mod.ExportedFunction(fInitializeEngine)
		allocFunc        = mod.ExportedFunction(fAllocate)
		deallocFunc      = mod.ExportedFunction(fDeallocate)
	)

	c.exportedFuncs = map[string]api.Function{
		fAllocate:        allocFunc,
		fDeallocate:      deallocFunc,
		fSnapshot:        mod.ExportedFunction(fSnapshot),
		fEvaluateVariant: mod.ExportedFunction(fEvaluateVariant),
		fEvaluateBoolean: mod.ExportedFunction(fEvaluateBoolean),
		fSeedSnapshot:    mod.ExportedFunction(fSeedSnapshot),
		fGetSnapshot:     mod.ExportedFunction(fGetSnapshot),
		fEvaluateBatch:   mod.ExportedFunction(fEvaluateBatch),
		fListFlags:       mod.ExportedFunction(fListFlags),
	}

	// allocate namespace
	nsPtr, err := allocFunc.Call(ctx, uint64(len(c.cfg.Namespace)))
	if err != nil {
		return nil, fmt.Errorf("failed to allocate memory for namespace: %w", err)
	}

	if !mod.Memory().Write(uint32(nsPtr[0]), []byte(c.cfg.Namespace)) {
		return nil, fmt.Errorf("failed to write namespace to memory")
	}

	// Get initial snapshot URL (always uses polling endpoint)
	initialURL := c.pollingSnapshotURL()

	// fetch initial state
	state, err := c.fetch(ctx, initialURL, "")
	fetchErr := err
	if err != nil {
		if cfg.ErrorStrategy == ErrorStrategyFallback {
			c.mu.Lock()
			c.err = err
			c.mu.Unlock()
			state = c.emptyPayload(c.cfg.Namespace)
		} else {
			return nil, fmt.Errorf("failed to fetch initial state: %w", err)
		}
	}

	// set initial etag
	c.etag = state.etag

	// allocate payload
	pmPtr, err := allocFunc.Call(ctx, uint64(len(state.payload)))
	if err != nil {
		return nil, fmt.Errorf("failed to allocate memory for payload: %w", err)
	}
	if !mod.Memory().Write(uint32(pmPtr[0]), state.payload) {
		return nil, fmt.Errorf("failed to write payload to memory")
	}

	// initialize engine
	res, err := initializeEngine.Call(ctx, nsPtr[0], uint64(len(c.cfg.Namespace)), pmPtr[0], uint64(len(state.payload)))
	if err != nil {
		return nil, fmt.Errorf("failed to initialize engine: %w", err)
	}
	if len(res) < 1 || res[0] == 0 {
		return nil, fmt.Errorf("failed to initialize engine: invalid pointer returned")
	}
	c.engine = uint32(res[0])

	if cfg.Snapshot != "" {
		if err := c.seedSnapshot(ctx, cfg.Snapshot); err != nil {
			return nil, fmt.Errorf("failed initialize engine from snapshot: %w", err)
		}
		if fetchErr == nil {
			if err := c.updateSnapshot(ctx, state.payload); err != nil {
				return nil, fmt.Errorf("failed initialize engine with fetched state: %w", err)
			}
		}
	}

	c.wg.Add(1)
	go func() {
		defer c.wg.Done()
		for {
			select {
			case <-ctx.Done():
				return
			case err := <-c.errChan:
				if err != nil {
					c.mu.Lock()
					c.err = err
					// clear the etag so the next successful fetch returns a
					// body and the client recovers from the error state
					c.etag = ""
					c.mu.Unlock()
				}
			}
		}
	}()

	// Listeners added now hear only about changes applied after the initial
	// state, which is already loaded.
	for _, fn := range cfg.StateUpdateListeners {
		c.updates.add(fn)
	}

	c.wg.Add(1)
	go func() {
		defer c.wg.Done()
		if err := c.handleUpdates(ctx); err != nil {
			c.errChan <- err
		}
	}()

	// create a new context for the http operations so any timeouts
	// are independent of the client context
	fctx, cancel := context.WithCancel(context.Background())

	c.wg.Add(1)
	go func() {
		defer c.wg.Done()
		<-ctx.Done()
		// cancel the http context so any pending requests are cancelled if we're closing
		cancel()
	}()

	c.wg.Add(1)
	go func() {
		defer c.wg.Done()
		switch cfg.FetchMode {
		case FetchModeStreaming:
			c.startStreaming(fctx)
		case FetchModePolling:
			c.startPolling(fctx)
		}
	}()

	return c, nil
}

// Err returns the last error that occurred.
func (c *Client) Err() error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.err
}

// AddStateUpdateListener registers fn to be called after the client applies
// changed flag state, and returns a function that removes it.
//
// Listeners are called only when evaluable state actually changes, including
// recovery from a fetch error. They are not called for the initial state, so
// read the flags you need once when you register. Listeners run in the order
// they were added on a single goroutine owned by the client; changes that
// arrive while they run are coalesced into one follow-up call. A listener may
// evaluate flags, add or remove listeners, or call Close. A panic in a
// listener is recovered and logged with log/slog.
//
// Close waits for a listener that is already running, so no listener is
// called after Close returns. A listener must not block on a lock held by the
// goroutine that calls Close. When Close is called from a listener it returns
// without waiting, the remaining listeners are skipped, and calls the listener
// makes on the closed client return ErrClientClosed.
func (c *Client) AddStateUpdateListener(fn func()) (remove func()) {
	return c.updates.add(fn)
}

// GetSnapshot returns a base64-encoded snapshot of the current flag state.
func (c *Client) GetSnapshot(ctx context.Context) (string, error) {
	getSnapshotFunc, ok := c.exportedFuncs[fGetSnapshot]
	if !ok {
		return "", errors.New("failed find get_snapshot function")
	}
	deallocFunc := c.exportedFuncs[fDeallocate]

	c.mu.Lock()
	defer c.mu.Unlock()

	if c.closed {
		return "", ErrClientClosed
	}

	res, err := getSnapshotFunc.Call(ctx, uint64(c.engine))
	if err != nil {
		return "", fmt.Errorf("failed call get_snapshot: %w", err)
	}
	if len(res) < 1 {
		return "", fmt.Errorf("failed call get_snapshot: no result returned")
	}

	ptr, length := decodePtr(res[0])
	b, ok := c.mod.Memory().Read(ptr, length)
	if !ok {
		_, _ = deallocFunc.Call(ctx, uint64(ptr), uint64(length))
		return "", fmt.Errorf("failed read result from memory")
	}

	result := make([]byte, len(b))
	copy(result, b)
	if _, err := deallocFunc.Call(ctx, uint64(ptr), uint64(length)); err != nil {
		return "", fmt.Errorf("failed deallocate memory: %w", err)
	}

	snapshot, err := decodeResult[string](result)
	if err != nil {
		return "", err
	}
	return *snapshot, nil
}

func (c *Client) seedSnapshot(ctx context.Context, snapshot string) error {
	seedSnapshotFunc, ok := c.exportedFuncs[fSeedSnapshot]
	if !ok {
		return errors.New("failed find seed_snapshot function")
	}
	return c.callWASMWithPayload(ctx, seedSnapshotFunc, []byte(snapshot))
}

func (c *Client) updateSnapshot(ctx context.Context, payload []byte) error {
	snapshotFunc, ok := c.exportedFuncs[fSnapshot]
	if !ok {
		return errors.New("failed find snapshot function")
	}
	return c.callWASMWithPayload(ctx, snapshotFunc, payload)
}

func (c *Client) callWASMWithPayload(ctx context.Context, fn api.Function, payload []byte) error {
	allocFunc := c.exportedFuncs[fAllocate]
	deallocFunc := c.exportedFuncs[fDeallocate]

	c.mu.Lock()
	defer c.mu.Unlock()

	if c.closed {
		return ErrClientClosed
	}

	payloadPtr, err := allocFunc.Call(ctx, uint64(len(payload)))
	if err != nil {
		return fmt.Errorf("failed allocate memory payload: %w", err)
	}
	if !c.mod.Memory().Write(uint32(payloadPtr[0]), payload) {
		_, _ = deallocFunc.Call(ctx, payloadPtr[0], uint64(len(payload)))
		return fmt.Errorf("failed write payload memory")
	}

	res, err := fn.Call(ctx, uint64(c.engine), payloadPtr[0], uint64(len(payload)))
	if _, deallocErr := deallocFunc.Call(ctx, payloadPtr[0], uint64(len(payload))); deallocErr != nil {
		return fmt.Errorf("failed deallocate memory: %w", deallocErr)
	}
	if err != nil {
		return fmt.Errorf("failed call wasm function: %w", err)
	}
	if len(res) < 1 {
		return fmt.Errorf("failed call wasm function: no result returned")
	}

	ptr, length := decodePtr(res[0])
	b, ok := c.mod.Memory().Read(ptr, length)
	if !ok {
		_, _ = deallocFunc.Call(ctx, uint64(ptr), uint64(length))
		return fmt.Errorf("failed read result from memory")
	}

	result := make([]byte, len(b))
	copy(result, b)
	if _, err := deallocFunc.Call(ctx, uint64(ptr), uint64(length)); err != nil {
		return fmt.Errorf("failed deallocate memory: %w", err)
	}

	return decodeStatus(result)
}

// EvaluateVariant performs evaluation for a variant flag.
func (c *Client) EvaluateVariant(ctx context.Context, req *EvaluationRequest) (*VariantEvaluationResponse, error) {
	if c.cfg.Hook != nil {
		c.cfg.Hook.Before(ctx, BeforeHookData{FlagKey: req.FlagKey})
	}

	result, err := c.evaluateWASM(ctx, fEvaluateVariant, req)
	if err != nil {
		return nil, err
	}

	variantResult, err := decodeResult[VariantEvaluationResponse](result)
	if err != nil {
		return nil, err
	}

	if c.cfg.Hook != nil {
		c.cfg.Hook.After(ctx, AfterHookData{
			FlagKey:     variantResult.FlagKey,
			FlagType:    "variant",
			Value:       variantResult.VariantKey,
			Reason:      variantResult.Reason,
			SegmentKeys: slices.Clone(variantResult.SegmentKeys),
		})
	}

	return variantResult, nil
}

// EvaluateBoolean performs evaluation for a boolean flag.
func (c *Client) EvaluateBoolean(ctx context.Context, req *EvaluationRequest) (*BooleanEvaluationResponse, error) {
	if c.cfg.Hook != nil {
		c.cfg.Hook.Before(ctx, BeforeHookData{FlagKey: req.FlagKey})
	}

	result, err := c.evaluateWASM(ctx, fEvaluateBoolean, req)
	if err != nil {
		return nil, err
	}

	booleanResult, err := decodeResult[BooleanEvaluationResponse](result)
	if err != nil {
		return nil, err
	}

	if c.cfg.Hook != nil {
		c.cfg.Hook.After(ctx, AfterHookData{
			FlagKey:     booleanResult.FlagKey,
			FlagType:    "boolean",
			Value:       strconv.FormatBool(booleanResult.Enabled),
			Reason:      booleanResult.Reason,
			SegmentKeys: slices.Clone(booleanResult.SegmentKeys),
		})
	}

	return booleanResult, nil
}

// EvaluateBatch performs evaluation for a batch of flags.
func (c *Client) EvaluateBatch(ctx context.Context, requests []*EvaluationRequest) (*BatchEvaluationResponse, error) {
	if c.cfg.Hook != nil {
		for _, req := range requests {
			c.cfg.Hook.Before(ctx, BeforeHookData{FlagKey: req.FlagKey})
		}
	}

	result, err := c.evaluateWASM(ctx, fEvaluateBatch, requests)
	if err != nil {
		return nil, err
	}

	batchResult, err := decodeResult[BatchEvaluationResponse](result)
	if err != nil {
		return nil, err
	}

	if c.cfg.Hook != nil {
		for _, resp := range batchResult.Responses {
			switch resp.Type {
			case "VARIANT_EVALUATION_RESPONSE_TYPE":
				if resp.VariantEvaluationResponse != nil {
					c.cfg.Hook.After(ctx, AfterHookData{
						FlagKey:     resp.VariantEvaluationResponse.FlagKey,
						FlagType:    "variant",
						Value:       resp.VariantEvaluationResponse.VariantKey,
						Reason:      resp.VariantEvaluationResponse.Reason,
						SegmentKeys: slices.Clone(resp.VariantEvaluationResponse.SegmentKeys),
					})
				}
			case "BOOLEAN_EVALUATION_RESPONSE_TYPE":
				if resp.BooleanEvaluationResponse != nil {
					c.cfg.Hook.After(ctx, AfterHookData{
						FlagKey:     resp.BooleanEvaluationResponse.FlagKey,
						FlagType:    "boolean",
						Value:       strconv.FormatBool(resp.BooleanEvaluationResponse.Enabled),
						Reason:      resp.BooleanEvaluationResponse.Reason,
						SegmentKeys: slices.Clone(resp.BooleanEvaluationResponse.SegmentKeys),
					})
				}
			}
		}
	}

	return batchResult, nil
}

// ListFlags lists all flags.
func (c *Client) ListFlags(ctx context.Context) ([]Flag, error) {
	// list_flags allocates in wasm memory, so calls must not run concurrently
	c.mu.Lock()
	defer c.mu.Unlock()

	if c.closed {
		return nil, ErrClientClosed
	}

	if c.err != nil && c.cfg.ErrorStrategy == ErrorStrategyFail {
		return nil, c.err
	}

	listFlagsFunc, ok := c.exportedFuncs[fListFlags]
	if !ok {
		return nil, errors.New("failed to find list_flags function")
	}

	res, err := listFlagsFunc.Call(ctx, uint64(c.engine))
	if err != nil {
		return nil, fmt.Errorf("failed to call list_flags: %w", err)
	}

	if len(res) < 1 {
		return nil, fmt.Errorf("failed to call list_flags: no result returned")
	}

	var (
		ptr, length = decodePtr(res[0])
		deallocFunc = c.exportedFuncs[fDeallocate]
	)

	b, ok := c.mod.Memory().Read(ptr, length)
	if !ok {
		_, _ = deallocFunc.Call(ctx, uint64(ptr), uint64(length))
		return nil, fmt.Errorf("failed to read result from memory")
	}

	// make a copy of the result before deallocating
	result := make([]byte, len(b))
	copy(result, b)

	// clean up memory
	if _, err := deallocFunc.Call(ctx, uint64(ptr), uint64(length)); err != nil {
		return nil, fmt.Errorf("failed to deallocate memory: %w", err)
	}

	var listResult *ListFlagsResult
	if err := json.Unmarshal(result, &listResult); err != nil {
		return nil, fmt.Errorf("failed to unmarshal flags: %w", err)
	}

	if listResult == nil {
		return nil, errors.New("failed to unmarshal flags: nil")
	}

	if listResult.Status != statusSuccess {
		return nil, errors.New(listResult.ErrorMessage)
	}

	return *listResult.Result, nil
}

// Close cleans up the allocated resources.
func (c *Client) Close(ctx context.Context) (err error) {
	c.closeOnce.Do(func() {
		// stop listener dispatch first and wait for a running listener,
		// unless Close is called from that listener
		c.updates.close()

		// signal background goroutines to stop
		c.cancel()

		// wait for all background goroutines to finish
		c.wg.Wait()

		// close channels
		close(c.snapshotChan)
		close(c.errChan)

		// when Close is called from a listener, that listener may still
		// evaluate, so destroy the engine under the lock and mark the client
		// closed for any later calls
		c.mu.Lock()
		defer c.mu.Unlock()
		c.closed = true

		if c.engine != 0 {
			// destroy engine
			dealloc := c.mod.ExportedFunction(fDestroyEngine)
			_, _ = dealloc.Call(ctx, uint64(c.engine))
		}

		// closing the runtime will close the module too and deallocate all memory
		err = c.runtime.Close(ctx)
	})

	return err
}

// unexported

func decodePtr(ptr uint64) (uint32, uint32) {
	return uint32(ptr >> 32), uint32(ptr)
}

func decodeResult[R any](payload []byte) (*R, error) {
	var decoded *Result[R]
	if err := json.Unmarshal(payload, &decoded); err != nil {
		return nil, fmt.Errorf("failed to unmarshal result: %w", err)
	}

	if decoded == nil {
		return nil, fmt.Errorf("failed to unmarshal result: nil")
	}

	if decoded.Status != statusSuccess {
		return nil, errors.New(decoded.ErrorMessage)
	}

	if decoded.Result == nil {
		return nil, fmt.Errorf("failed to unmarshal result: nil result")
	}

	return decoded.Result, nil
}

func decodeStatus(payload []byte) error {
	var decoded *Result[json.RawMessage]
	if err := json.Unmarshal(payload, &decoded); err != nil {
		return fmt.Errorf("failed to unmarshal result: %w", err)
	}
	if decoded == nil {
		return fmt.Errorf("failed to unmarshal result: nil")
	}
	if decoded.Status != statusSuccess {
		return errors.New(decoded.ErrorMessage)
	}
	return nil
}

type snapshot struct {
	payload []byte
	etag    string
}

func (c *Client) handleUpdates(ctx context.Context) error {
	for {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case s, ok := <-c.snapshotChan:
			if !ok {
				return nil
			}

			// an empty payload is a 304: the state is unchanged
			if len(s.payload) == 0 {
				c.mu.Lock()
				c.etag = s.etag
				c.mu.Unlock()
				continue
			}

			var (
				allocFunc    = c.exportedFuncs[fAllocate]
				deallocFunc  = c.exportedFuncs[fDeallocate]
				snapshotFunc = c.mod.ExportedFunction(fSnapshot)
			)

			c.mu.Lock()
			// allocate memory for the new payload
			pmPtr, err := allocFunc.Call(ctx, uint64(len(s.payload)))
			if err != nil {
				c.mu.Unlock()
				return fmt.Errorf("failed to allocate memory for payload: %w", err)
			}

			// write the new payload to memory
			if !c.mod.Memory().Write(uint32(pmPtr[0]), s.payload) {
				c.mu.Unlock()
				_, _ = deallocFunc.Call(ctx, uint64(pmPtr[0]), uint64(len(s.payload)))
				return fmt.Errorf("failed to write payload to memory")
			}

			// update the engine with the new snapshot while holding the lock
			res, err := snapshotFunc.Call(ctx, uint64(c.engine), pmPtr[0], uint64(len(s.payload)))

			// always deallocate the memory after we're done with it
			if _, err := deallocFunc.Call(ctx, uint64(pmPtr[0]), uint64(len(s.payload))); err != nil {
				c.mu.Unlock()
				return fmt.Errorf("failed to deallocate memory: %w", err)
			}
			if err != nil {
				c.mu.Unlock()
				return fmt.Errorf("failed to update engine: %w", err)
			}
			if len(res) < 1 {
				c.mu.Unlock()
				return errors.New("failed to update engine: no result returned")
			}

			ptr, length := decodePtr(res[0])
			b, ok := c.mod.Memory().Read(ptr, length)
			result := slices.Clone(b)
			if _, err := deallocFunc.Call(ctx, uint64(ptr), uint64(length)); err != nil {
				c.mu.Unlock()
				return fmt.Errorf("failed to deallocate memory: %w", err)
			}

			var applied *bool
			if !ok {
				err = errors.New("failed to read result from memory")
			} else {
				applied, err = decodeResult[bool](result)
			}
			if err != nil {
				// keep the old state, and drop the etag so the next fetch
				// returns a body instead of a 304 for the state that failed
				c.err = fmt.Errorf("failed to update engine: %w", err)
				c.etag = ""
				c.mu.Unlock()
				continue
			}

			// the engine reports whether evaluable state changed; recovering
			// from an error state counts as a change too
			changed := *applied || c.err != nil
			c.etag = s.etag
			c.err = nil
			c.mu.Unlock()

			if changed {
				c.updates.publish()
			}
		}
	}
}

// startPolling starts the background polling for the given update interval.
func (c *Client) startPolling(ctx context.Context) {
	ticker := time.NewTicker(c.cfg.UpdateInterval)
	defer ticker.Stop()

	url := c.getSnapshotURL()

	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			c.mu.RLock()
			etag := c.etag
			c.mu.RUnlock()

			snapshot, err := c.fetch(ctx, url, etag)
			if err != nil {
				if errors.Is(err, context.Canceled) {
					return
				}
				c.errChan <- err
				continue
			}

			c.snapshotChan <- snapshot
		}
	}
}

func (c *Client) newRequest(ctx context.Context, url string) (*http.Request, error) {
	req, err := http.NewRequestWithContext(ctx, "GET", url, nil)
	if err != nil {
		return nil, fmt.Errorf("failed to create request: %w", err)
	}

	req.Header.Set("Accept", "application/json")
	req.Header.Set("User-Agent", "flipt-client-go/"+Version)

	if shouldIncludeLegacyHeaders(url) {
		req.Header.Set("x-flipt-accept-server-version", "1.47.0")

		if c.cfg.Environment != "" {
			req.Header.Set("x-flipt-environment", c.cfg.Environment)
		}
	}

	if c.cfg.Authentication != nil {
		switch auth := c.cfg.Authentication.(type) {
		case clientTokenAuthentication:
			req.Header.Set("Authorization", "Bearer "+auth.Token)
		case jwtAuthentication:
			req.Header.Set("Authorization", "JWT "+auth.Token)
		}
	}
	return req, nil
}

func shouldIncludeLegacyHeaders(rawURL string) bool {
	return !isClientV2Path(rawURL)
}

func isClientV2Path(rawURL string) bool {
	parsed, err := neturl.Parse(rawURL)
	if err == nil && parsed.Path != "" {
		return strings.HasPrefix(parsed.Path, "/client/v2/")
	}

	return strings.Contains(rawURL, "/client/v2/")
}

// fetch fetches the snapshot for the given namespace.
func (c *Client) fetch(ctx context.Context, url, etag string) (snapshot, error) {
	return doWithRetry(ctx, 3, func(ctx context.Context) (snapshot, error) {
		req, err := c.newRequest(ctx, url)
		if err != nil {
			return snapshot{}, err
		}
		if etag != "" {
			req.Header.Set("If-None-Match", etag)
		}

		resp, err := c.cfg.HTTPClient.Do(req)
		if resp != nil {
			defer func() {
				_, _ = io.Copy(io.Discard, resp.Body)
				_ = resp.Body.Close()
			}()
		}

		if err != nil {
			if isTransientError(err) {
				err = newRetryableError(err)
			}
			return snapshot{}, err
		}

		// always read the entire body so the connection can be reused
		body, err := io.ReadAll(resp.Body)
		if err != nil {
			return snapshot{}, err
		}

		if resp.StatusCode == http.StatusNotModified {
			return snapshot{etag: etag}, nil
		}

		if resp.StatusCode != http.StatusOK {
			return snapshot{}, &networkError{msg: fmt.Sprintf("unexpected status code: %d", resp.StatusCode), status: resp.StatusCode}
		}

		etag = resp.Header.Get("ETag")
		return snapshot{payload: body, etag: etag}, nil
	})
}

type streamChunk struct {
	Result json.RawMessage `json:"result"`
}

// startStreaming starts the background streaming.
func (c *Client) startStreaming(ctx context.Context) {
	for {
		select {
		case <-ctx.Done():
			return
		default:
			if err := c.initiateStream(ctx); err != nil {
				if errors.Is(err, context.Canceled) {
					return
				}
				c.errChan <- err
			}
		}
	}
}

func (c *Client) initiateStream(ctx context.Context) error {
	url := c.getSnapshotURL()
	_, err := doWithRetry(ctx, 0, func(ctx context.Context) (struct{}, error) {
		req, err := c.newRequest(ctx, url)
		if err != nil {
			return struct{}{}, err
		}

		resp, err := c.cfg.HTTPClient.Do(req)
		if err != nil {
			return struct{}{}, newRetryableError(err)
		}

		// Ensure response body is closed when we're done
		defer func() {
			_ = resp.Body.Close()
		}()

		if resp.StatusCode != http.StatusOK {
			return struct{}{}, newRetryableError(&networkError{msg: fmt.Sprintf("unexpected status code: %d", resp.StatusCode), status: resp.StatusCode})
		}

		if err := c.handleStream(ctx, resp.Body); err != nil && ctx.Err() == nil {
			return struct{}{}, err
		}
		return struct{}{}, nil
	})
	return err
}

func (c *Client) handleStream(ctx context.Context, r io.ReadCloser) error {
	var (
		reader = bufio.NewReaderSize(r, 32*1024)
		buffer bytes.Buffer

		readErrCh = make(chan error, 1)
		readCh    = make(chan []byte, 1)
		readWG    sync.WaitGroup
	)

	readWG.Add(1)
	go func() {
		defer readWG.Done()
		defer func() {
			close(readCh)
			close(readErrCh)
		}()

		for {
			chunk, err := reader.ReadBytes('\n')
			if len(chunk) > 0 {
				select {
				case readCh <- chunk:
				case <-ctx.Done():
				}
			}

			if err != nil {
				select {
				case readErrCh <- err:
				case <-ctx.Done():
				}
				return
			}
		}
	}()
	defer readWG.Wait()

	for {
		select {
		case <-ctx.Done():
			_ = r.Close()
			if errors.Is(ctx.Err(), context.Canceled) {
				return nil
			}
			return ctx.Err()
		case err, ok := <-readErrCh:
			if !ok {
				return nil
			}
			if errors.Is(err, io.EOF) {
				return nil
			}
			return err
		case rawChunk, ok := <-readCh:
			if !ok {
				continue
			}
			if len(rawChunk) > 0 {
				if buffer.Len()+len(rawChunk) > maxStreamBufferSize {
					return fmt.Errorf("stream buffer exceeded %d bytes without a complete JSON message", maxStreamBufferSize)
				}
				buffer.Write(rawChunk)
				if json.Valid(buffer.Bytes()) {
					var chunk streamChunk
					if err := json.Unmarshal(buffer.Bytes(), &chunk); err != nil {
						return fmt.Errorf("failed to unmarshal stream chunk: %w", err)
					}

					// Send the result directly as the payload
					select {
					case <-ctx.Done():
						if ctx.Err() == context.Canceled {
							return nil
						}
						return ctx.Err()
					case c.snapshotChan <- snapshot{payload: chunk.Result}:
					}
					buffer.Reset()
				}
			}
		}
	}
}

// evaluateWASM evaluates the given function name with the given request.
func (c *Client) evaluateWASM(ctx context.Context, funcName string, request any) ([]byte, error) {
	c.mu.RLock()
	if c.closed {
		c.mu.RUnlock()
		return nil, ErrClientClosed
	}
	if c.err != nil && c.cfg.ErrorStrategy == ErrorStrategyFail {
		c.mu.RUnlock()
		return nil, c.err
	}
	c.mu.RUnlock()

	reqBytes, err := json.Marshal(request)
	if err != nil {
		return nil, fmt.Errorf("failed to marshal request: %w", err)
	}

	var (
		allocFunc   = c.exportedFuncs[fAllocate]
		deallocFunc = c.exportedFuncs[fDeallocate]
	)

	c.mu.Lock()
	defer c.mu.Unlock()

	if c.closed {
		return nil, ErrClientClosed
	}

	reqPtr, err := allocFunc.Call(ctx, uint64(len(reqBytes)))
	if err != nil {
		return nil, fmt.Errorf("failed to allocate memory for request: %w", err)
	}

	if !c.mod.Memory().Write(uint32(reqPtr[0]), reqBytes) {
		_, _ = deallocFunc.Call(ctx, reqPtr[0], uint64(len(reqBytes)))
		return nil, fmt.Errorf("failed to write request to memory")
	}

	evalFunc, ok := c.exportedFuncs[funcName]
	if !ok {
		_, _ = deallocFunc.Call(ctx, reqPtr[0], uint64(len(reqBytes)))
		return nil, fmt.Errorf("failed to call %s: function not found", funcName)
	}

	res, err := evalFunc.Call(ctx, uint64(c.engine), reqPtr[0], uint64(len(reqBytes)))
	if err != nil {
		_, _ = deallocFunc.Call(ctx, reqPtr[0], uint64(len(reqBytes)))
		return nil, fmt.Errorf("failed to call %s: %w", funcName, err)
	}

	// clean up request memory
	if _, err := deallocFunc.Call(ctx, reqPtr[0], uint64(len(reqBytes))); err != nil {
		return nil, fmt.Errorf("failed to deallocate memory: %w", err)
	}

	if len(res) < 1 {
		return nil, fmt.Errorf("failed to call %s: no result returned", funcName)
	}

	ptr, length := decodePtr(res[0])
	b, ok := c.mod.Memory().Read(ptr, length)
	if !ok {
		_, _ = deallocFunc.Call(ctx, uint64(ptr), uint64(length))
		return nil, fmt.Errorf("failed to read result from memory")
	}

	// make a copy of the result before deallocating
	result := make([]byte, len(b))
	copy(result, b)

	// clean up result memory
	if _, err := deallocFunc.Call(ctx, uint64(ptr), uint64(length)); err != nil {
		return nil, fmt.Errorf("failed to deallocate memory: %w", err)
	}

	return result, nil
}

// isTransientError determines if an error is transient and should be retried
func isTransientError(err error) bool {
	if err == nil {
		return false
	}

	// check for specific HTTP status codes if the error is a network error
	var netErr *networkError
	if errors.As(err, &netErr) {
		if netErr.Status() > 400 && (netErr.Status() == http.StatusTooManyRequests ||
			netErr.Status() == http.StatusBadGateway ||
			netErr.Status() == http.StatusServiceUnavailable ||
			netErr.Status() == http.StatusGatewayTimeout) {
			return true
		}
		return false
	}

	// check for network errors
	var netErr2 net.Error
	if errors.As(err, &netErr2) {
		return netErr2.Timeout()
	}

	// check for specific network operation errors
	var opErr *net.OpError
	if errors.As(err, &opErr) {
		return opErr.Temporary() || opErr.Timeout()
	}

	// check for DNS temporary failures
	var dnsErr *net.DNSError
	if errors.As(err, &dnsErr) {
		return dnsErr.Temporary()
	}

	// some errors are always considered temporary
	if errors.Is(err, io.ErrUnexpectedEOF) {
		return true
	}

	// Check for HTTP/2 stream errors
	var streamErr *http2.StreamError
	if errors.As(err, &streamErr) {
		switch streamErr.Code {
		case http2.ErrCodeInternal, // INTERNAL_ERROR
			http2.ErrCodeProtocol,        // PROTOCOL_ERROR
			http2.ErrCodeEnhanceYourCalm: // ENHANCE_YOUR_CALM
			return true
		}
	}

	// Check for HTTP/2 GoAway errors
	if goAwayErr, ok := errors.AsType[http2.GoAwayError](err); ok { //nolint:staticcheck
		// Consider connection-level issues as transient
		switch goAwayErr.ErrCode {
		case http2.ErrCodeNo,
			http2.ErrCodeInternal,
			http2.ErrCodeFlowControl,
			http2.ErrCodeEnhanceYourCalm:
			return true
		}
	}

	return false
}

func (c *Client) pollingSnapshotURL() string {
	url := c.cfg.URL + fmt.Sprintf(snapshotPath, neturl.PathEscape(c.cfg.Namespace))
	if c.cfg.Reference != "" {
		url += "?reference=" + neturl.QueryEscape(c.cfg.Reference)
	}
	return url
}

// getSnapshotURL returns the URL for fetching snapshots based on the fetch mode
func (c *Client) getSnapshotURL() string {
	switch c.cfg.FetchMode {
	case FetchModeStreaming:
		// Streaming uses a different endpoint for v2 API
		return c.cfg.URL + fmt.Sprintf(streamingPath, neturl.PathEscape(c.cfg.Environment), neturl.PathEscape(c.cfg.Namespace))
	case FetchModePolling:
		// Polling uses the single namespace snapshot endpoint
		return c.pollingSnapshotURL()
	default:
		// This should never happen as we validate fetch mode during initialization
		return ""
	}
}

func (c *Client) emptyPayload(namespace string) snapshot {
	emptyPayload := fmt.Sprintf(`{"namespace":{"key":"%s"},"flags":[]}`, namespace)
	return snapshot{payload: []byte(emptyPayload), etag: ""}
}
