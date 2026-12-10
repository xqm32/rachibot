// Package app wires shared runtime dependencies, providers, and lifecycle helpers
// for the server and bot entrypoints.
package app

import (
	"context"
	"log/slog"
	"net/http"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/cards"
	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/config"
	"github.com/xqm32/rachibot/internal/memos"
	"github.com/xqm32/rachibot/internal/pipeline"
	"github.com/xqm32/rachibot/internal/provider/gemini"
	"github.com/xqm32/rachibot/internal/provider/opencode"
	"github.com/xqm32/rachibot/internal/provider/openrouter"
	"github.com/xqm32/rachibot/internal/server"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telegram"
	"github.com/xqm32/rachibot/internal/telemetry"
)

// App holds the initialized runtime components shared by server and bot entrypoints.
type App struct {
	Cfg          config.Config
	KV           *store.RedisStore
	httpClients  []*http.Client
	Memos        *memos.Client
	Pipeline     *pipeline.Pipeline
	Bot          *telegram.Bot
	Server       *server.Server
	bgCtx        context.Context
	cancelBG     context.CancelFunc
	shutdownOTel func(context.Context) error
}

func newCore(ctx context.Context, serviceName string, requireBot bool) (*App, error) {
	cfg := config.Load()

	shutdownOTel, err := telemetry.SetupOTel(ctx, serviceName)
	if err != nil {
		slog.WarnContext(ctx, "opentelemetry initialization failed; tracing disabled", "err", err)
		shutdownOTel = nil
	}

	kv, err := store.NewRedisStore(cfg.RedisURL)
	if err != nil {
		if shutdownOTel != nil {
			shutCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			_ = shutdownOTel(shutCtx)
			cancel()
		}
		return nil, err
	}

	sharedTransport := telemetry.WrapTransport(config.NewBaseTransport())

	aiHTTPClient := config.NewHTTPClientWithTransport(10*time.Minute, sharedTransport)
	apiHTTPClient := config.NewHTTPClientWithTransport(30*time.Second, sharedTransport)

	mainS3 := store.NewS3StoreWithHTTPClient(cfg.S3, apiHTTPClient)
	logsS3 := store.NewS3StoreWithHTTPClient(cfg.LogsS3, apiHTTPClient)

	publicHTTPClient := config.NewSafePublicHTTPClient(20 * time.Second)
	publicHTTPClient.Transport = telemetry.WrapTransport(publicHTTPClient.Transport)

	memosClient := memos.NewClient(cfg.MemosURL, cfg.MemosToken, apiHTTPClient)
	orProvider := openrouter.NewProvider(cfg.OpenRouterAPIKey, aiHTTPClient).
		WithDownloadHTTPClient(publicHTTPClient)
	gemProvider := gemini.NewProvider(cfg.GoogleAPIKey, aiHTTPClient).
		WithAPIVersion(cfg.GoogleGenAIAPIVersion).
		WithDownloadHTTPClient(publicHTTPClient)
	ocProvider := opencode.NewProvider(cfg.OpenCodeURL, cfg.OpenCodeServerPassword, aiHTTPClient)

	deps := &command.Deps{
		KV:                    kv,
		LogsS3:                logsS3,
		Memos:                 memosClient,
		OpenRouter:            orProvider,
		GitHubToken:           cfg.GitHubToken,
		GoogleAPIKey:          cfg.GoogleAPIKey,
		LOLAPIToken:           cfg.LOLAPIToken,
		AliyunAccessKeyID:     cfg.AliyunAccessKeyID,
		AliyunAccessKeySecret: cfg.AliyunAccessKeySecret,
		AliyunSecurityToken:   cfg.AliyunSecurityToken,
		HTTPClient:            apiHTTPClient,
		PublicHTTPClient:      publicHTTPClient,
	}

	bgCtx, cancelBG := context.WithCancel(context.Background())
	pipe := pipeline.New(pipeline.Options{
		BaseContext:     bgCtx,
		Deps:            deps,
		KV:              kv,
		MainS3:          mainS3,
		Memos:           memosClient,
		Gemini:          gemProvider,
		OpenRouter:      orProvider,
		Decider:         orProvider,
		OpenCode:        ocProvider,
		RateLimitPerMin: cfg.RateLimitPerMin,
	})

	httpClients := []*http.Client{aiHTTPClient, publicHTTPClient}
	var bot *telegram.Bot
	if requireBot || cfg.BotToken != "" {
		tgHTTPClient := config.NewHTTPClientWithTransport(60*time.Second, sharedTransport)
		httpClients = append(httpClients, tgHTTPClient)
		cardRenderer := cards.NewRenderer(cfg.FuzzyMatchURL, cfg.CER, apiHTTPClient).
			WithDownloadHTTPClient(publicHTTPClient)
		bot = telegram.NewBot(telegram.Config{
			BotToken:    cfg.BotToken,
			Cards:       cardRenderer,
			BaseContext: bgCtx,
		}, pipe, tgHTTPClient)
	}

	return &App{
		Cfg:          cfg,
		KV:           kv,
		httpClients:  httpClients,
		Memos:        memosClient,
		Pipeline:     pipe,
		Bot:          bot,
		bgCtx:        bgCtx,
		cancelBG:     cancelBG,
		shutdownOTel: shutdownOTel,
	}, nil
}

// NewServer constructs the full HTTP server runtime (including Telegram & Memos webhook handling).
func NewServer(ctx context.Context) (*App, error) {
	a, err := newCore(ctx, "rachibot-server", false)
	if err != nil {
		return nil, err
	}
	a.Server = server.New(server.Options{
		BotToken:              a.Cfg.BotToken,
		APIToken:              a.Cfg.APIToken,
		TelegramWebhookSecret: a.Cfg.TelegramWebhookSecret,
		MemosWebhookSecret:    a.Cfg.MemosWebhookSecret,
		Pinger:                a.KV,
		Memos:                 a.Memos,
		Pipeline:              a.Pipeline,
		Bot:                   a.Bot,
		BaseContext:           a.bgCtx,
	})
	return a, nil
}

// NewBot constructs the Telegram long-polling worker runtime without allocating an HTTP webhook server.
func NewBot(ctx context.Context) (*App, error) {
	return newCore(ctx, "rachibot-bot", true)
}

// Drain stops admitting new work and drains worker pools in topological DAG order:
// first upstream edge pools (Server / Bot), then downstream Pipeline pool, sharing one grace deadline.
func (a *App) Drain(grace time.Duration) {
	a.drainUntil(grace, time.Now().Add(grace))
}

func (a *App) drainUntil(grace time.Duration, deadline time.Time) {
	if a.Server != nil {
		a.Server.Close()
	}
	if a.Bot != nil {
		a.Bot.Close()
	}

	if grace <= 0 {
		if a.Pipeline != nil {
			a.Pipeline.Close()
		}
		if a.cancelBG != nil {
			a.cancelBG()
		}
		return
	}

	var edgeDone chan struct{}
	if a.Server != nil || a.Bot != nil {
		edgeDone = make(chan struct{})
		go func() {
			var edgeWG sync.WaitGroup
			if a.Server != nil {
				edgeWG.Go(a.Server.Wait)
			}
			if a.Bot != nil {
				edgeWG.Go(a.Bot.Wait)
			}
			edgeWG.Wait()
			close(edgeDone)
		}()
	}
	edgeCompleted := waitDoneDeadline(edgeDone, deadline)

	// Close downstream Pipeline only after upstream edge tasks have entered or completed,
	// avoiding bg.ErrPoolClosed on in-flight Telegram/Memos webhook tasks.
	if a.Pipeline != nil {
		a.Pipeline.Close()
	}

	var pipeDone chan struct{}
	pipeCompleted := a.Pipeline == nil
	if a.Pipeline != nil && edgeCompleted {
		pipeDone = make(chan struct{})
		go func() {
			a.Pipeline.Wait()
			close(pipeDone)
		}()
		waitDeadline := deadline
		if time.Until(waitDeadline) <= 0 {
			// Check whether Pipeline is already idle when edgeCompleted landed right at deadline.
			waitDeadline = time.Now().Add(time.Millisecond)
		}
		pipeCompleted = waitDoneDeadline(pipeDone, waitDeadline)
	}

	if !edgeCompleted || !pipeCompleted {
		slog.Warn("drain timeout exceeded; canceling remaining background tasks", "grace", grace.String())
		if a.cancelBG != nil {
			a.cancelBG()
		}
		if a.Pipeline != nil && pipeDone == nil {
			pipeDone = make(chan struct{})
			go func() {
				a.Pipeline.Wait()
				close(pipeDone)
			}()
		}
		postDeadline := time.Now().Add(2 * time.Second)
		_ = waitDoneDeadline(edgeDone, postDeadline)
		_ = waitDoneDeadline(pipeDone, postDeadline)
	}
}

func waitDoneDeadline(done <-chan struct{}, deadline time.Time) bool {
	if done == nil {
		return true
	}
	select {
	case <-done:
		return true
	default:
	}
	rem := time.Until(deadline)
	if rem <= 0 {
		return false
	}
	timer := time.NewTimer(rem)
	defer timer.Stop()
	select {
	case <-done:
		return true
	case <-timer.C:
		return false
	}
}

// Close releases background contexts, idle HTTP connections, telemetry exporters, and Redis sockets.
func (a *App) Close() {
	if a.cancelBG != nil {
		a.cancelBG()
	}
	for _, c := range a.httpClients {
		if c != nil {
			c.CloseIdleConnections()
		}
	}
	if a.shutdownOTel != nil {
		shutCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		if err := a.shutdownOTel(shutCtx); err != nil {
			slog.Error("shutdown opentelemetry failed", "err", err)
		}
		cancel()
	}
	if a.KV != nil {
		if err := a.KV.Close(); err != nil {
			slog.Error("close redis failed", "err", err)
		}
	}
}
