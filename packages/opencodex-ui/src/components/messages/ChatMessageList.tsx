import { MessageRenderingProvider } from "./MessageRenderingProvider";
import { CodexFollowupContext } from "./CodexFollowupContext";
import { ChatImageProvider } from "./ChatImageProvider";
import { ChatVisualizationContext } from "./ChatVisualizationContext";
import { createChatVisualizationResolver } from "../../stores/files/chatVisualizationLoader";
/**
 * Renders the chat message list component for the OpenCodex UI.
 */
import { observer } from "mobx-react-lite";
import ArrowDownwardRoundedIcon from "@mui/icons-material/ArrowDownwardRounded";
import {
  Box,
  Button,
  CircularProgress,
  Dialog,
  DialogActions,
  DialogContent,
  DialogTitle,
  IconButton,
  TextField,
  Tooltip
} from "@mui/material";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  Fragment,
  type ChangeEvent,
  type FormEvent,
  type KeyboardEvent
} from "react";
import { flushSync } from "react-dom";
import { useTranslation } from "react-i18next";

import type {
  OpenCodexReasoningEffort
} from "@open-codex-ui/opencodex-protocol";

import type { ChatStore } from "../../stores/chat/ChatStore";
import type { RootStore } from "../../stores/RootStore";
import { EMPTY_COLLABORATION_EVENTS } from "../../stores/collaboration/CollaborationEventIndex";
import { ModelSettingsFields } from "../chat/ModelSettingsFields";
import { TurnDiagnosticDialogX } from "../dialogs/TurnDiagnosticDialog";
import { ChatTurnViewX } from "./ChatTurnView";
import { CollaborationThreadContextX } from "./CollaborationThreadContext";
import { getVisibleTurns } from "./chatTimelineWindow";
import type { OpenSubAgentDialog } from "../threads/subAgentDialog";
import { useChatTimelineScroll } from "./useChatTimelineScroll";
import { placeWorkspaceHistory } from "./workspaceHistoryPlacement";
import { WorkspaceTransitionNoticeX } from "./WorkspaceTransitionNotice";

type ChatMessageListProps = {
  store: RootStore;
  chatStore: ChatStore;
  onOpenSubAgentDialog: OpenSubAgentDialog;
};

type TurnDiagnosticSelection = {
  threadId: string;
  sourceId: string | null;
  turnId: string;
};

/**
 * Renders the chat message list component.
 *
 * @param props Component props.
 *
 * @returns Nothing.
 */
export function ChatMessageList({
  store,
  chatStore,
  onOpenSubAgentDialog
}: ChatMessageListProps) {
  const { t } = useTranslation();
  const lastMessageRef = useRef<HTMLElement | null>(null);
  const currentThread = chatStore.thread;
  const [editedMessage, setEditedMessage] = useState<string | null>(null);
  const [turnDiagnosticSelection, setTurnDiagnosticSelection] =
    useState<TurnDiagnosticSelection | null>(null);
  const isTurnDiagnosticsVisible = store.settings.developerMode;
  const isWorking = chatStore.runtime.isWorking || chatStore.runtime.isStartingTurn;
  const sourceId = chatStore.sourceId;
  const codexThreadId = chatStore.codexThreadId;
  const turnErrorLog = useMemo(() => (
    codexThreadId === null ? undefined : store.chatEventLogStore.turnErrorsForThread(codexThreadId, sourceId)
  ), [codexThreadId, sourceId, store]);
  const visualizationWorkspace = chatStore.visualizationWorkspace;
  const visualizationsEnabled = store.settings.chatVisualizationsEnabled !== false;
  const visualizations = useMemo(() => ({
    enabled: visualizationsEnabled,
    resolve: createChatVisualizationResolver(store, {
      workspace: visualizationWorkspace, sourceId, threadId: codexThreadId
    })
  }), [store, visualizationWorkspace, sourceId, codexThreadId, visualizationsEnabled]);
  const handleOpenLink = useCallback((href: string) => {
    chatStore.openLink(href);
  }, [chatStore]);
  const handleNavigateThread = useCallback((threadId: string) => {
    onOpenSubAgentDialog(currentThread, threadId);
  }, [currentThread, onOpenSubAgentDialog]);
  const readCollaborationEventsForTurn = useCallback((turnId: string) => {
    if (sourceId === null) {
      return EMPTY_COLLABORATION_EVENTS;
    }

    return store.collaborationStore.readTurnEvents(sourceId, currentThread.id, turnId);
  }, [currentThread.id, sourceId, store]);

  useEffect(() => {
    void chatStore.workspaceHistory.load();
  }, [chatStore, currentThread.id, sourceId]);

  useEffect(() => {
    if (sourceId === null) {
      return;
    }

    void store.collaborationStore
      .loadThreadEvents(sourceId, currentThread.id)
      .catch(() => undefined);
  }, [currentThread.id, sourceId, store]);

  useEffect(() => {
    setEditedMessage(null);
    setTurnDiagnosticSelection(null);
    store.chatTurnDiagnosticStore.close();
  }, [chatStore, chatStore.thread.id, store]);

  useEffect(() => {
    if (!isTurnDiagnosticsVisible) {
      setTurnDiagnosticSelection(null);
      store.chatTurnDiagnosticStore.close();
    }
  }, [isTurnDiagnosticsVisible, store]);

  const {
    containerRef,
    contentRef,
    visibleTurnCount,
    hiddenOlderTurnCount,
    showScrollToBottom,
    handleScroll,
    handleScrollToBottom
  } = useChatTimelineScroll(chatStore);
  const visibleTurnStores = getVisibleTurns(chatStore.timeline.turnStores, visibleTurnCount);
  const workspaceHistory = placeWorkspaceHistory(chatStore.workspaceHistory.events, chatStore.timeline.turns,
    visibleTurnStores.map(turn => turn.id), chatStore.timeline.hasMoreOlderMessages);
  const firstWorkspaceNotices = (workspaceHistory.get(null) ?? []).map(event => (
    <WorkspaceTransitionNoticeX key={event.id} event={event} />
  ));
  const workspaceHistoryError = chatStore.workspaceHistory.error === null ? null : (
    <Button onClick={() => void chatStore.workspaceHistory.load()}>
      {t("workspaceHistory.retry")}</Button>
  );

  const handleStartEdit = useCallback((content: string): void => {
    setEditedMessage(content);
  }, []);

  const handleOpenTurnDiagnostic = useCallback((turnId: string): void => {
    if (!isTurnDiagnosticsVisible) {
      return;
    }

    setTurnDiagnosticSelection({
      threadId: currentThread.id,
      sourceId,
      turnId
    });
  }, [currentThread.id, isTurnDiagnosticsVisible, sourceId]);

  function handleCloseTurnDiagnostic(): void {
    store.chatTurnDiagnosticStore.close();
    setTurnDiagnosticSelection(null);
  }

  function handleCancelEdit(): void {
    setEditedMessage(null);
  }

  function handleEditChange(event: ChangeEvent<HTMLInputElement>): void {
    setEditedMessage(event.target.value);
  }

  function handleModelChange(value: string | null): void {
    chatStore.composer.setModel(value);
  }

  function handleEffortChange(value: OpenCodexReasoningEffort): void {
    chatStore.composer.setReasoningEffort(value);
  }

  function handleServiceTierChange(value: string | null): void {
    chatStore.composer.setServiceTier(value);
  }

  function handleSubmitEdit(event: FormEvent<HTMLFormElement>): void {
    event.preventDefault();
    submitEditMessage();
  }

  function handleEditKeyDown(event: KeyboardEvent<HTMLDivElement>): void {
    if (!event.ctrlKey || event.key !== "Enter") {
      return;
    }

    event.preventDefault();
    submitEditMessage();
  }

  function submitEditMessage(): void {
    if (editedMessage === null) {
      return;
    }

    const submittedMessage = editedMessage;
    const submittedAttachments = chatStore.actions.editableLastUserItem?.attachments ?? [];
    const submittedModel = chatStore.composer.selectedModel;
    const submittedReasoningEffort = chatStore.composer.reasoningEffort;
    const submittedServiceTier = chatStore.composer.selectedServiceTier;

    flushSync(() => {
      setEditedMessage(null);
    });

    const wasAccepted = chatStore.actions.editLast(
      submittedMessage,
      submittedAttachments,
      submittedModel,
      submittedReasoningEffort,
      [],
      submittedServiceTier
    );

    if (!wasAccepted) {
      setEditedMessage(submittedMessage);
    }
  }

  return (
    <MessageRenderingProvider store={store.messageRenderingStore} sourceId={sourceId} threadId={currentThread.id}>
    <ChatVisualizationContext.Provider value={visualizations}>
    <CodexFollowupContext.Provider value={chatStore.composer}>
    <ChatImageProvider port={store} sourceId={sourceId} projectPath={currentThread.projectPath}
      onOpenLink={handleOpenLink}>
    <Box
      sx={{
        display: "flex",
        position: "relative",
        minHeight: 0,
        minWidth: 0,
        width: "100%",
        maxWidth: "100%",
        flex: "1 1 auto"
      }}
    >
      <Box
        ref={containerRef}
        onScroll={handleScroll}
        sx={{
          display: "flex",
          flex: "1 1 auto",
          flexDirection: "column",
          alignItems: "stretch",
          minHeight: 0,
          minWidth: 0,
          width: "100%",
          maxWidth: "100%",
          overflowX: "hidden",
          overflowY: "auto",
          px: 2,
          py: 2.25
        }}
      >
        <Box
          ref={contentRef}
          sx={{
            display: "flex",
            flex: "0 0 auto",
            flexDirection: "column",
            alignItems: "stretch",
            gap: 1.25,
            minWidth: 0,
            width: "100%"
          }}
        >
          {chatStore.timeline.isLoadingOlderMessages ? (
            <Box sx={{ display: "flex", justifyContent: "center", py: 1 }}>
              <CircularProgress size={18} thickness={5} />
            </Box>
          ) : null}
          <CollaborationThreadContextX
            collaborationStore={store.collaborationStore}
            sourceId={sourceId}
            currentThread={currentThread}
            onNavigateThread={handleNavigateThread}
          />
          {workspaceHistoryError}{firstWorkspaceNotices}
          {visibleTurnStores.map((turnStore, index) => (
            <Fragment key={turnStore.id}>
            <ChatTurnViewX
              key={turnStore.id}
              turnStore={turnStore}
              activeTurnId={chatStore.runtime.activeTurnId}
              isWorking={isWorking}
              isLastTurn={index === visibleTurnStores.length - 1}
              chatActions={chatStore.actions}
              readCollaborationEventsForTurn={readCollaborationEventsForTurn}
              turnErrorLog={turnErrorLog}
              currentThread={currentThread}
              lastMessageRef={lastMessageRef}
              onOpenLink={handleOpenLink}
              onNavigateThread={handleNavigateThread}
              onStartEdit={handleStartEdit}
              onOpenTurnDiagnostic={handleOpenTurnDiagnostic}
              showTurnDiagnostic={isTurnDiagnosticsVisible}
            />
            {(workspaceHistory.get(turnStore.id) ?? []).map(event => <WorkspaceTransitionNoticeX key={event.id} event={event} />)}
            </Fragment>
          ))}
          <Box
            aria-hidden="true"
            sx={{
              width: 1,
              height: "1px",
              mt: "-1px",
              flex: "0 0 auto",
              overflow: "hidden",
              pointerEvents: "none"
            }}
          />
        </Box>
      </Box>
      <Tooltip title={t("chat.scrollToBottom")}>
        <Box
          component="span"
          sx={{
            position: "absolute",
            right: 30,
            bottom: 0,
            zIndex: 3,
            height: 80,
            display: "flex",
            alignItems: "flex-start",
            justifyContent: "center",
            width: 64,
            overflow: "hidden",
            pointerEvents: showScrollToBottom ? "auto" : "none",
          }}
        >
          <IconButton
            aria-label={t("chat.scrollToBottom")}
            className="scroll-to-bottom-button"
            color="primary"
            size="large"
            onClick={handleScrollToBottom}
            sx={{
              bgcolor: "#ffffff",
              boxShadow: 4,
              color: "primary.main",
              animation: showScrollToBottom
                ? "opencodex-scroll-button-rise 360ms cubic-bezier(0.22, 1, 0.36, 1)"
                : "none",
              mt: 2,
              opacity: 0.7,
              transform: showScrollToBottom ? "translateY(0)" : "translateY(64px)",
              transition: "opacity 160ms ease, background-color 160ms ease, transform 180ms ease",
              "&:hover": {
                bgcolor: "#ffffff",
                opacity: 1
              }
            }}
          >
            <ArrowDownwardRoundedIcon />
          </IconButton>
        </Box>
      </Tooltip>
      <Dialog open={editedMessage !== null} fullWidth maxWidth="md" onClose={handleCancelEdit}>
        <Box component="form" onSubmit={handleSubmitEdit}>
          <DialogTitle>{t("message.editLast")}</DialogTitle>
          <DialogContent dividers>
            <TextField
              value={editedMessage ?? ""}
              autoFocus
              multiline
              minRows={6}
              fullWidth
              onChange={handleEditChange}
              onKeyDown={handleEditKeyDown}
            />
          </DialogContent>
          <DialogActions
            sx={{
              alignItems: "center",
              gap: 1,
              justifyContent: "space-between",
              px: 3
            }}
          >
            <ModelSettingsFields
              selectedModel={chatStore.composer.selectedModel}
              reasoningEffort={chatStore.composer.reasoningEffort}
              reasoningEfforts={store.appStore.getReasoningEffortOptions(chatStore.composer.selectedModel)}
              selectedServiceTier={chatStore.composer.selectedServiceTier}
              modelOptions={store.appStore.modelOptions}
              serviceTierOptions={store.appStore.getServiceTierOptions(chatStore.composer.selectedModel)}
              onModelChange={handleModelChange}
              onReasoningEffortChange={handleEffortChange}
              onServiceTierChange={handleServiceTierChange}
            />
            <Box sx={{ display: "flex", gap: 1 }}>
              <Button type="button" onClick={handleCancelEdit}>
                {t("message.cancelEdit")}
              </Button>
              <Button variant="contained" type="submit">
                {t("message.submitEdit")}
              </Button>
            </Box>
          </DialogActions>
        </Box>
      </Dialog>
      {turnDiagnosticSelection !== null && isTurnDiagnosticsVisible ? (
        <TurnDiagnosticDialogX
          open
          store={store}
          threadId={turnDiagnosticSelection.threadId}
          sourceId={turnDiagnosticSelection.sourceId}
          turnId={turnDiagnosticSelection.turnId}
          onClose={handleCloseTurnDiagnostic}
        />
      ) : null}
    </Box>
    </ChatImageProvider>
    </CodexFollowupContext.Provider>
    </ChatVisualizationContext.Provider>
    </MessageRenderingProvider>
  );
}

export const ChatMessageListX = observer(ChatMessageList);
