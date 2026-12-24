package processor

import (
	"context"
	"slices"
	"sync"
	"testing"
	"time"

	"github.com/zfogg/gotel/go"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
)

type exporter struct {
	mu    sync.Mutex
	spans []sdktrace.ReadOnlySpan
}

func (e *exporter) ExportSpans(_ context.Context, spans []sdktrace.ReadOnlySpan) error {
	e.mu.Lock()
	defer e.mu.Unlock()
	e.spans = append(e.spans, spans...)
	return nil
}
func (e *exporter) Shutdown(context.Context) error { return nil }

func TestOperationsRetainErrorsBetweenHealthySamples(t *testing.T) {
	ex := &exporter{}
	processor := New(Config{Application: gotel.NewApplication("test"), Exporter: ex, HealthyEvery: 20})
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(processor))
	defer provider.Shutdown(context.Background())
	// Use the provider directly so the test does not replace process globals.
	ctx, span := provider.Tracer("test/background").Start(context.WithValue(t.Context(), operationKey{}, &operationState{name: "job"}), "test.job")
	span.SetStatus(2, "failure")
	span.End()
	_ = ctx
	flush, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if err := processor.ForceFlush(flush); err != nil {
		t.Fatal(err)
	}
	ex.mu.Lock()
	defer ex.mu.Unlock()
	if len(ex.spans) != 1 {
		t.Fatalf("exported spans=%d, want 1", len(ex.spans))
	}
}

func TestDisableSpanNamePrefixPreservesRetention(t *testing.T) {
	ex := &exporter{}
	processor := New(Config{Application: gotel.NewApplication("test"), Exporter: ex, HealthyEvery: 20, DisableSpanNamePrefix: true})
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(processor))
	defer provider.Shutdown(context.Background())
	_, span := provider.Tracer("test/background").Start(context.WithValue(t.Context(), operationKey{}, &operationState{name: "job"}), "test.job")
	span.SetStatus(2, "failure")
	span.End()
	if err := processor.ForceFlush(t.Context()); err != nil {
		t.Fatal(err)
	}
	ex.mu.Lock()
	defer ex.mu.Unlock()
	if len(ex.spans) != 1 || ex.spans[0].Name() != "job" || ex.spans[0].Status().Code != 2 {
		t.Fatal("name policy changed retention or error status")
	}
}

type blockedExporter struct {
	started, release chan struct{}
	sizes            []int
}

func (e *blockedExporter) ExportSpans(_ context.Context, spans []sdktrace.ReadOnlySpan) error {
	if len(e.sizes) == 0 {
		close(e.started)
		<-e.release
	}
	e.sizes = append(e.sizes, len(spans))
	return nil
}
func (*blockedExporter) Shutdown(context.Context) error { return nil }

func TestBacklogCoalescesWithoutSplittingTraces(t *testing.T) {
	ex := &blockedExporter{started: make(chan struct{}), release: make(chan struct{})}
	p := New(Config{Application: gotel.NewApplication("test"), Exporter: ex, BatchSpanLimit: 4})
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(p))
	tracer := provider.Tracer("test")
	emit := func(n int) {
		ctx, root := tracer.Start(t.Context(), "root")
		for i := 1; i < n; i++ {
			_, child := tracer.Start(ctx, "child")
			child.End()
		}
		root.End()
	}
	emit(1)
	<-ex.started
	for _, n := range []int{2, 1, 2, 2, 6, 1} {
		emit(n)
	}
	close(ex.release)
	if err := provider.ForceFlush(t.Context()); err != nil {
		t.Fatal(err)
	}
	emit(2)
	if err := provider.Shutdown(t.Context()); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(ex.sizes, []int{1, 3, 4, 6, 1, 2}) {
		t.Fatalf("export sizes %v", ex.sizes)
	}
}
