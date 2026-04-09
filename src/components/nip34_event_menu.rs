#[cfg(feature = "nostr")]
use super::{
	visibility_blocking, CommandBlocking, CommandInfo, Component,
	DrawableComponent, EventState,
};
#[cfg(feature = "nostr")]
use crate::{
	keys::{key_match, SharedKeyConfig},
	queue::{InternalEvent, Queue},
	strings,
	ui::style::SharedTheme,
};
#[cfg(feature = "nostr")]
use anyhow::Result;
#[cfg(feature = "nostr")]
use asyncgit::sync::CommitId;
#[cfg(feature = "nostr")]
use crossterm::event::{Event, KeyCode};
#[cfg(feature = "nostr")]
use ratatui::{
	backend::Backend,
	layout::{Alignment, Rect},
	style::Style,
	text::{Line, Span},
	widgets::{Block, Borders, Clear, Paragraph},
	Frame,
};

#[cfg(feature = "nostr")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Nip34EventType {
	Patch,              // 1617
	PullRequest,        // 1618
	PullRequestUpdate,  // 1619
	Issue,              // 1621
	StatusOpen,         // 1630
	StatusApplied,      // 1631
	StatusClosed,       // 1632
	StatusDraft,        // 1633
	RepoAnnouncement,   // 30617
	RepoState,          // 30618
	UserGraspList,      // 10317
}

#[cfg(feature = "nostr")]
impl Nip34EventType {
	fn label(&self) -> &'static str {
		match self {
			Self::Patch => "Patch (1617)",
			Self::PullRequest => "Pull Request (1618)",
			Self::PullRequestUpdate => "PR Update (1619)",
			Self::Issue => "Issue (1621)",
			Self::StatusOpen => "Status: Open (1630)",
			Self::StatusApplied => "Status: Applied (1631)",
			Self::StatusClosed => "Status: Closed (1632)",
			Self::StatusDraft => "Status: Draft (1633)",
			Self::RepoAnnouncement => "Repo Announcement (30617)",
			Self::RepoState => "Repo State (30618)",
			Self::UserGraspList => "User Grasp List (10317)",
		}
	}

	fn hotkey(&self) -> &'static str {
		match self {
			Self::Patch => "p",
			Self::PullRequest => "r",
			Self::PullRequestUpdate => "u",
			Self::Issue => "i",
			Self::StatusOpen => "o",
			Self::StatusApplied => "a",
			Self::StatusClosed => "c",
			Self::StatusDraft => "d",
			Self::RepoAnnouncement => "A",
			Self::RepoState => "R",
			Self::UserGraspList => "L",
		}
	}

	fn all() -> &'static [Self] {
		&[
			Self::Patch,
			Self::PullRequest,
			Self::PullRequestUpdate,
			Self::Issue,
			Self::StatusOpen,
			Self::StatusApplied,
			Self::StatusClosed,
			Self::StatusDraft,
			Self::RepoAnnouncement,
			Self::RepoState,
			Self::UserGraspList,
		]
	}
}

#[cfg(feature = "nostr")]
pub struct Nip34EventMenuComponent {
	visible: bool,
	selected_idx: usize,
	queue: Queue,
	key_config: SharedKeyConfig,
	theme: SharedTheme,
	marked_commits: Vec<CommitId>,
}

#[cfg(feature = "nostr")]
impl Nip34EventMenuComponent {
	pub fn new(
		queue: &Queue,
		theme: SharedTheme,
		key_config: SharedKeyConfig,
	) -> Self {
		Self {
			visible: false,
			selected_idx: 0,
			queue: queue.clone(),
			key_config,
			theme,
			marked_commits: Vec::new(),
		}
	}

	pub fn show(&mut self, commits: Vec<CommitId>) {
		self.visible = true;
		self.marked_commits = commits;
		self.selected_idx = 0;
	}

	fn hide(&mut self) {
		self.visible = false;
	}

	fn select(&mut self) {
		let event_type = Nip34EventType::all()[self.selected_idx];
		let event = match event_type {
			Nip34EventType::Patch => {
				InternalEvent::NostrSubmitPatches(
					self.marked_commits.clone(),
				)
			}
			// TODO: implement other event types
			_ => {
				log::warn!(
					"Event type {:?} not yet implemented",
					event_type
				);
				return;
			}
		};
		self.queue.push(event);
		self.hide();
	}

	fn move_selection(&mut self, down: bool) {
		let len = Nip34EventType::all().len();
		if down {
			self.selected_idx = (self.selected_idx + 1) % len;
		} else {
			self.selected_idx =
				if self.selected_idx == 0 { len - 1 } else { self.selected_idx - 1 };
		}
	}
}

#[cfg(feature = "nostr")]
impl DrawableComponent for Nip34EventMenuComponent {
	fn draw<B: Backend>(
		&self,
		f: &mut Frame<B>,
		area: Rect,
	) -> Result<()> {
		if !self.visible {
			return Ok(());
		}

		let block = Block::default()
			.title(" NIP-34 Event Type ")
			.borders(Borders::ALL)
			.border_style(self.theme.block(true));

		let inner = block.inner(area);
		f.render_widget(Clear, area);
		f.render_widget(block, area);

		let mut lines = Vec::new();
		for (idx, event_type) in Nip34EventType::all().iter().enumerate()
		{
			let is_selected = idx == self.selected_idx;
			let style = if is_selected {
				self.theme.block(true)
			} else {
				Style::default()
			};

			let hotkey = format!("[{}]", event_type.hotkey());
			let label = event_type.label();
			lines.push(Line::from(vec![
				Span::styled(hotkey, style),
				Span::raw(" "),
				Span::styled(label, style),
			]));
		}

		let para = Paragraph::new(lines).alignment(Alignment::Left);
		f.render_widget(para, inner);

		Ok(())
	}
}

#[cfg(feature = "nostr")]
impl Component for Nip34EventMenuComponent {
	fn commands(
		&self,
		out: &mut Vec<CommandInfo>,
		force_all: bool,
	) -> CommandBlocking {
		if self.visible || force_all {
			out.push(CommandInfo::new(
				strings::commands::navigate_tree(
					&self.key_config,
				),
				true,
				self.visible,
			));
			out.push(CommandInfo::new(
				strings::commands::confirm_action(
					&self.key_config,
				),
				true,
				self.visible,
			));
			out.push(CommandInfo::new(
				strings::commands::close_popup(
					&self.key_config,
				),
				true,
				self.visible,
			));
		}
		visibility_blocking(self)
	}

	fn event(
		&mut self,
		ev: &Event,
	) -> Result<EventState> {
		if !self.visible {
			return Ok(EventState::NotConsumed);
		}

		if let Event::Key(key) = ev {
			if key_match(
				key,
				self.key_config.keys.move_up,
			) {
				self.move_selection(false);
				return Ok(EventState::Consumed);
			} else if key_match(
				key,
				self.key_config.keys.move_down,
			) {
				self.move_selection(true);
				return Ok(EventState::Consumed);
			} else if key_match(
				key,
				self.key_config.keys.enter,
			) {
				self.select();
				return Ok(EventState::Consumed);
			} else if key_match(key, self.key_config.keys.exit_popup)
			{
				self.hide();
				return Ok(EventState::Consumed);
			}

			// Try hotkey shortcuts
			if let KeyCode::Char(c) = key.code {
				for (idx, event_type) in
					Nip34EventType::all().iter().enumerate()
				{
					if event_type.hotkey().contains(c)
					{
						self.selected_idx = idx;
						self.select();
						return Ok(EventState::Consumed);
					}
				}
			}
		}

		Ok(EventState::NotConsumed)
	}

	fn is_visible(&self) -> bool {
		self.visible
	}

	fn hide(&mut self) {
		self.visible = false;
	}

	fn show(&mut self) -> Result<()> {
		self.visible = true;
		Ok(())
	}
}
