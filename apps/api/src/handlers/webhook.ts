import { Bindings, Request } from "../types.js";
import { Hono } from "hono/quick";
import { WorkflowRunEvent } from "@octokit/webhooks-types";
import { Webhooks } from "@octokit/webhooks";

const app = new Hono<{ Bindings: Bindings }>();
const CANARY_ROLE_ID = "1266782388168560952";

app.post("/webhook", async (c) => {
	const secret = c.env.CANARY_UPLOAD_SECRET;
	const signature = c.req.header("x-hub-signature-256");
	if (!secret || !signature || !/^sha256=[a-f0-9]{64}$/.test(signature)) {
		return c.json({ error: "Unauthorized" }, 401);
	}

	const rawBody = await c.req.text();
	const webhooks = new Webhooks({ secret });
	if (!(await webhooks.verify(rawBody, signature))) {
		return c.json({ error: "Unauthorized" }, 401);
	}

	let body: unknown;
	try {
		body = JSON.parse(rawBody);
	} catch {
		return c.json({ error: "Invalid JSON" }, 400);
	}

	// if it's a workflow run use that type
	if (body && typeof body === "object" && "workflow_run" in body) {
		console.log("handling workflow run event");
		const payload = body as WorkflowRunEvent;
		const isSuccesfulRun =
			payload.action === "completed" &&
			payload.workflow_run?.conclusion === "success";

		if (!isSuccesfulRun) {
			return c.json({ error: "Not a successful run" });
		}

		if (payload.workflow?.name === "Canary") {
			return await handleCanaryRun({ c, payload });
		}
	}

	return c.json({ error: "Unable to handle webhook" });
});

async function handleCanaryRun({
	c,
	payload,
}: {
	c: Request;
	payload: WorkflowRunEvent;
}) {
	const sha = payload.workflow_run.head_sha;
	if (typeof sha !== "string" || sha.length !== 40 || /[^a-f0-9]/i.test(sha)) {
		return c.json({ error: "Invalid commit SHA" }, 400);
	}

	await fetch(c.env.CANARY_WEBHOOK_URL, {
		method: "POST",
		headers: {
			"Content-Type": "application/json",
		},
		body: JSON.stringify({
			allowed_mentions: { parse: [], roles: [CANARY_ROLE_ID] },
			content: `<@&${CANARY_ROLE_ID}> New Overlayed Canary version uploaded [${sha}](<https://github.com/overlayeddev/overlayed/commit/${sha}>)

You can download it on [overlayed.dev/canary](<https://overlayed.dev/canary>)
`,
		}),
	});

	return c.json(
		{
			status: "success",
		},
		200,
	);
}

export default app;
