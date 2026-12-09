package command

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func handleCalc(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	expr, err := mustNonEmptyArg(rest, inv.Ref, "calc <expression>")
	if err != nil {
		return nil, err
	}
	out, err := evalCalcExpr(expr)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleCIDR(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	arg, err := mustNonEmptyArg(rest, inv.Ref, "cidr <ip/prefix>")
	if err != nil {
		return nil, err
	}
	out, err := formatCIDRInfo(arg)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleCron(_ context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	expr, err := mustNonEmptyArg(rest, inv.Ref, "cron <min hour dom month dow>")
	if err != nil {
		return nil, err
	}
	out, err := formatCronSchedule(expr, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleB64Encode(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	input := rest
	if input == "" {
		input = inv.Ref
	}
	if input == "" {
		return nil, model.ErrBadInput("usage: b64e <text>")
	}
	return textResp(encodeBase64(input)), nil
}

func handleB64Decode(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	raw, err := mustNonEmptyArg(rest, inv.Ref, "b64d <base64>")
	if err != nil {
		return nil, err
	}
	out, err := decodeBase64Flexible(raw)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleHash(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	algo := "sha256"
	for _, k := range []string{"sha256", "sha384", "sha512", "crc32"} {
		if inv.Tags.Has(k) {
			algo = k
			break
		}
	}
	first, tail := splitArg(rest)
	switch strings.ToLower(first) {
	case "sha256", "sha384", "sha512", "crc32":
		algo = strings.ToLower(first)
		rest = tail
	}
	if rest == "" {
		rest = inv.Ref
	}
	if rest == "" {
		return nil, model.ErrBadInput("usage: hash [sha256|sha384|sha512|crc32] <text>")
	}
	out, err := computeHash(algo, rest)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleUUID(_ context.Context, _ *Deps, _ dsl.Invocation, rest string) (model.Response, error) {
	out, err := generateUUIDs(rest)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}
