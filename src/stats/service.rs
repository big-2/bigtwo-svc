use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex as AsyncMutex, RwLock};

use crate::{
    bot::BotManager,
    event::{RoomEvent, RoomEventError, RoomEventHandler},
    game::Game,
    room::service::RoomService,
};

use super::{
    calculators::{CardCountScoreCalculator, TenPlusMultiplierCalculator},
    collectors::{CardsRemainingCollector, WinLossCollector},
    offline::{self, OfflineGame},
    repository::{GameHistoryRepository, StatsRepository},
    CalculationContext, CollectedData, GameResult, PlayerGameResult, RoomStats, ScoreCalculator,
    StatCollector, StatsError, StatsGameFilter,
};

pub struct StatsService {
    collectors: Vec<Arc<dyn StatCollector>>,
    calculators: Vec<Arc<dyn ScoreCalculator>>,
    repository: Arc<dyn StatsRepository>,
    game_history_repository: Option<Arc<dyn GameHistoryRepository>>,
    bot_manager: Option<Arc<BotManager>>,
    room_mutexes: Arc<RwLock<HashMap<String, Arc<AsyncMutex<()>>>>>,
}

impl StatsService {
    pub fn builder(repository: Arc<dyn StatsRepository>) -> StatsServiceBuilder {
        StatsServiceBuilder::new(repository)
    }

    #[allow(dead_code)] // Public API for inspecting configured collectors
    pub fn collectors(&self) -> Vec<Arc<dyn StatCollector>> {
        self.collectors.clone()
    }

    pub async fn process_completed_game(
        &self,
        room_id: &str,
        game: &Game,
        winner_uuid: &str,
    ) -> Result<(GameResult, RoomStats), StatsError> {
        let room_lock = self.room_lock(room_id).await;
        let _guard = room_lock.lock().await;

        // Capture timestamp once at the start
        let completed_at = chrono::Utc::now();
        let game_number = self.next_game_number(room_id).await?;
        let had_bots = self.room_contains_bots(room_id).await;

        let game_result = self
            .score_game(
                room_id,
                game_number,
                game,
                winner_uuid,
                had_bots,
                completed_at,
            )
            .await?;

        let inserted = if let Some(history_repository) = &self.game_history_repository {
            history_repository
                .record_completed_game(&game_result)
                .await?
        } else {
            true
        };

        if !inserted {
            let room_stats = self
                .repository
                .get_room_stats(room_id)
                .await?
                .unwrap_or_else(|| RoomStats {
                    room_id: room_id.to_string(),
                    ..RoomStats::default()
                });
            return Ok((game_result, room_stats));
        }

        // Record game and get updated stats in one operation
        let updated_room_stats = self.repository.record_game(game_result.clone()).await?;

        Ok((game_result, updated_room_stats))
    }

    /// Saves a game played on a device. False when it does not follow the rules or its id is
    /// taken by someone else. Saving the same game again changes nothing.
    pub async fn record_offline_game(
        &self,
        player_uuid: &str,
        display_name: &str,
        upload: &OfflineGame,
    ) -> Result<bool, StatsError> {
        let Some(replayed) = upload.replay(player_uuid, display_name) else {
            return Ok(false);
        };
        let completed_at = upload.finished_at.min(chrono::Utc::now());
        let mut game_result = self
            .score_game(
                offline::ROOM_ID,
                1,
                &replayed.game,
                &replayed.winner_uuid,
                true,
                completed_at,
            )
            .await?;
        game_result.game_id = replayed.game_id;
        game_result.started_at = completed_at;

        let history = self.history()?;
        if history.record_completed_game(&game_result).await? {
            return Ok(true);
        }
        let stored = history
            .get_completed_game_for_player(player_uuid, &game_result.game_id)
            .await?;
        Ok(stored.is_some())
    }

    /// The player's games from devices, newest first.
    pub async fn get_offline_games(
        &self,
        player_uuid: &str,
        limit: u32,
        before: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(Vec<OfflineGame>, Option<chrono::DateTime<chrono::Utc>>), StatsError> {
        let stored = self
            .history()?
            .get_games_with_hands(player_uuid, offline::ROOM_ID, before, limit)
            .await?;
        // A short page is the last one.
        let next_before = stored
            .last()
            .filter(|_| stored.len() == limit as usize)
            .map(|game| game.completed_at);
        let games = stored
            .iter()
            .filter_map(|game| OfflineGame::from_stored(game, player_uuid))
            .collect();
        Ok((games, next_before))
    }

    /// Gives one player's history to another.
    pub async fn merge_player(&self, from: &str, to: &str) -> Result<(), StatsError> {
        self.history()?.merge_player(from, to).await
    }

    /// Removes a player from history, keeping other people's games.
    pub async fn delete_player(&self, player_uuid: &str) -> Result<(), StatsError> {
        self.history()?.delete_player(player_uuid).await
    }

    fn history(&self) -> Result<&Arc<dyn GameHistoryRepository>, StatsError> {
        self.game_history_repository
            .as_ref()
            .ok_or_else(|| StatsError::Repository("Game history is not configured".to_string()))
    }

    async fn score_game(
        &self,
        room_id: &str,
        game_number: u32,
        game: &Game,
        winner_uuid: &str,
        had_bots: bool,
        completed_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<GameResult, StatsError> {
        let collected = self.collect_all(game, winner_uuid).await?;

        let player_metadata: Vec<(String, usize)> = game
            .players()
            .iter()
            .map(|p| (p.uuid.clone(), p.cards.len()))
            .collect();

        let (raw_scores, final_scores) = self.calculate_scores(
            &player_metadata,
            &collected,
            room_id,
            game_number,
            winner_uuid,
            had_bots,
            completed_at,
        );

        let players = self.build_player_results(game, winner_uuid, &raw_scores, &final_scores);
        let moves = game
            .move_log()
            .iter()
            .map(|mv| super::GameMoveResult {
                sequence: mv.sequence,
                player_uuid: mv.player_uuid.clone(),
                action: mv.action,
                cards: mv.cards.clone(),
            })
            .collect();

        Ok(GameResult {
            game_id: format!("{}:{}", game.id(), game.created_at().timestamp_millis()),
            room_id: room_id.to_string(),
            game_number,
            winner_uuid: winner_uuid.to_string(),
            players,
            moves,
            started_at: game.created_at(),
            completed_at,
            had_bots,
        })
    }

    pub async fn get_room_stats(&self, room_id: &str) -> Result<Option<RoomStats>, StatsError> {
        self.repository.get_room_stats(room_id).await
    }

    pub async fn get_player_profile_stats(
        &self,
        player_uuid: &str,
        display_name: &str,
        filter: StatsGameFilter,
    ) -> Result<Option<super::PlayerProfileStatsResponse>, StatsError> {
        match &self.game_history_repository {
            Some(repository) => {
                repository
                    .get_player_profile_stats(player_uuid, display_name, filter)
                    .await
            }
            None => Ok(None),
        }
    }

    pub async fn get_recent_games_for_player(
        &self,
        player_uuid: &str,
        limit: u32,
        before: Option<chrono::DateTime<chrono::Utc>>,
        filter: StatsGameFilter,
    ) -> Result<super::PlayerRecentGamesResponse, StatsError> {
        match &self.game_history_repository {
            Some(repository) => {
                repository
                    .get_recent_games_for_player(player_uuid, limit, before, filter)
                    .await
            }
            None => Ok(super::PlayerRecentGamesResponse {
                games: vec![],
                next_before: None,
            }),
        }
    }

    pub async fn get_completed_game_for_player(
        &self,
        player_uuid: &str,
        game_id: &str,
    ) -> Result<Option<super::CompletedGameDetailResponse>, StatsError> {
        match &self.game_history_repository {
            Some(repository) => {
                repository
                    .get_completed_game_for_player(player_uuid, game_id)
                    .await
            }
            None => Ok(None),
        }
    }

    pub async fn get_latest_completed_games_for_player(
        &self,
        player_uuid: &str,
        limit: u32,
        filter: StatsGameFilter,
    ) -> Result<Vec<super::CompletedGameDetailResponse>, StatsError> {
        match &self.game_history_repository {
            Some(repository) => {
                repository
                    .get_latest_completed_games_for_player(player_uuid, limit, filter)
                    .await
            }
            None => Ok(vec![]),
        }
    }

    pub async fn reset_room_stats(&self, room_id: &str) -> Result<(), StatsError> {
        self.repository.reset_room_stats(room_id).await?;
        self.clear_room_lock(room_id).await;
        Ok(())
    }

    /// Calculate scores for all players using registered calculators
    #[allow(clippy::too_many_arguments)]
    fn calculate_scores(
        &self,
        player_metadata: &[(String, usize)],
        collected: &[CollectedData],
        room_id: &str,
        game_number: u32,
        winner_uuid: &str,
        had_bots: bool,
        completed_at: chrono::DateTime<chrono::Utc>,
    ) -> (HashMap<String, i32>, HashMap<String, i32>) {
        let mut current_scores: HashMap<String, i32> = HashMap::new();
        let mut raw_scores: HashMap<String, i32> = HashMap::new();

        for (index, calculator) in self.calculators.iter().enumerate() {
            let snapshot_players: Vec<PlayerGameResult> = player_metadata
                .iter()
                .map(|(uuid, cards)| PlayerGameResult {
                    uuid: uuid.clone(),
                    display_name: uuid.clone(),
                    won: uuid == winner_uuid,
                    cards_remaining: *cards as u8,
                    raw_score: current_scores.get(uuid).copied().unwrap_or_default(),
                    final_score: current_scores.get(uuid).copied().unwrap_or_default(),
                    turns_taken: 0,
                    passes: 0,
                    plays: 0,
                    cards_played: 0,
                    started_first: false,
                    starting_hand: vec![],
                })
                .collect();

            let snapshot = GameResult {
                game_id: format!("{room_id}:{game_number}"),
                room_id: room_id.to_string(),
                game_number,
                winner_uuid: winner_uuid.to_string(),
                players: snapshot_players,
                moves: vec![],
                started_at: completed_at,
                completed_at,
                had_bots,
            };

            let context = CalculationContext::new(&snapshot, &current_scores);

            let mut next_scores = current_scores.clone();
            for (uuid, _) in player_metadata {
                let updated = calculator.calculate(uuid, collected, &context);
                next_scores.insert(uuid.clone(), updated);
            }

            if index == 0 {
                raw_scores = next_scores.clone();
            }

            current_scores = next_scores;
        }

        (raw_scores, current_scores)
    }

    async fn collect_all(
        &self,
        game: &Game,
        winner_uuid: &str,
    ) -> Result<Vec<CollectedData>, StatsError> {
        let mut collected = Vec::new();
        for collector in &self.collectors {
            collected.extend(collector.collect(game, winner_uuid).await?);
        }
        Ok(collected)
    }

    async fn room_lock(&self, room_id: &str) -> Arc<AsyncMutex<()>> {
        // Fast path: check if lock exists with read lock
        {
            let guard = self.room_mutexes.read().await;
            if let Some(lock) = guard.get(room_id) {
                return lock.clone();
            }
        }

        // Slow path: acquire write lock and create if needed
        // Note: or_insert_with is atomic - it only creates if the entry doesn't exist,
        // preventing duplicate mutex creation even if multiple threads reach here
        let mut guard = self.room_mutexes.write().await;
        guard
            .entry(room_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    async fn clear_room_lock(&self, room_id: &str) {
        let mut guard = self.room_mutexes.write().await;
        guard.remove(room_id);
    }

    async fn next_game_number(&self, room_id: &str) -> Result<u32, StatsError> {
        let existing = self.repository.get_room_stats(room_id).await?;
        Ok(existing.map(|stats| stats.games_played + 1).unwrap_or(1))
    }

    async fn room_contains_bots(&self, room_id: &str) -> bool {
        if let Some(bot_manager) = &self.bot_manager {
            let bots = bot_manager.get_bots_in_room(room_id).await;
            !bots.is_empty()
        } else {
            false
        }
    }

    fn build_player_results(
        &self,
        game: &Game,
        winner_uuid: &str,
        raw_scores: &HashMap<String, i32>,
        final_scores: &HashMap<String, i32>,
    ) -> Vec<PlayerGameResult> {
        game.players()
            .iter()
            .enumerate()
            .map(|(index, player)| {
                let mut turns_taken = 0_u32;
                let mut passes = 0_u32;
                let mut plays = 0_u32;
                let mut cards_played = 0_u32;

                for mv in game
                    .move_log()
                    .iter()
                    .filter(|mv| mv.player_uuid == player.uuid)
                {
                    turns_taken += 1;
                    match mv.action {
                        crate::game::MoveAction::Pass => passes += 1,
                        crate::game::MoveAction::Play => {
                            plays += 1;
                            cards_played += mv.cards.len() as u32;
                        }
                    }
                }

                PlayerGameResult {
                    uuid: player.uuid.clone(),
                    display_name: player.name.clone(),
                    won: player.uuid == winner_uuid,
                    cards_remaining: player.cards.len() as u8,
                    raw_score: raw_scores.get(&player.uuid).copied().unwrap_or_default(),
                    final_score: final_scores.get(&player.uuid).copied().unwrap_or_default(),
                    turns_taken,
                    passes,
                    plays,
                    cards_played,
                    started_first: index == 0,
                    starting_hand: game
                        .starting_hands()
                        .get(&player.uuid)
                        .cloned()
                        .unwrap_or_default(),
                }
            })
            .collect()
    }
}

pub struct StatsServiceBuilder {
    collectors: Vec<Arc<dyn StatCollector>>,
    calculators: Vec<Arc<dyn ScoreCalculator>>,
    repository: Arc<dyn StatsRepository>,
    game_history_repository: Option<Arc<dyn GameHistoryRepository>>,
    bot_manager: Option<Arc<BotManager>>,
}

impl StatsServiceBuilder {
    fn new(repository: Arc<dyn StatsRepository>) -> Self {
        Self {
            collectors: vec![
                Arc::new(CardsRemainingCollector::new()),
                Arc::new(WinLossCollector::new()),
            ],
            calculators: vec![
                Arc::new(CardCountScoreCalculator::new()),
                Arc::new(TenPlusMultiplierCalculator::new()),
            ],
            repository,
            game_history_repository: None,
            bot_manager: None,
        }
    }

    #[allow(dead_code)] // Builder method for adding collectors
    pub fn with_collector(mut self, collector: Arc<dyn StatCollector>) -> Self {
        self.collectors.push(collector);
        self
    }

    #[allow(dead_code)] // Builder method for adding calculators
    pub fn with_calculator(mut self, calculator: Arc<dyn ScoreCalculator>) -> Self {
        self.calculators.push(calculator);
        self
    }

    pub fn with_bot_manager(mut self, bot_manager: Arc<BotManager>) -> Self {
        self.bot_manager = Some(bot_manager);
        self
    }

    pub fn with_game_history_repository(
        mut self,
        game_history_repository: Arc<dyn GameHistoryRepository>,
    ) -> Self {
        self.game_history_repository = Some(game_history_repository);
        self
    }

    pub fn build(mut self) -> StatsService {
        self.calculators.sort_by_key(|c| c.priority());
        StatsService {
            collectors: self.collectors,
            calculators: self.calculators,
            repository: self.repository,
            game_history_repository: self.game_history_repository,
            bot_manager: self.bot_manager,
            room_mutexes: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

pub struct StatsRoomSubscriber {
    stats_service: Arc<StatsService>,
    room_service: Arc<RoomService>,
    event_bus: crate::event::EventBus,
}

impl StatsRoomSubscriber {
    pub fn new(
        stats_service: Arc<StatsService>,
        room_service: Arc<RoomService>,
        event_bus: crate::event::EventBus,
    ) -> Self {
        Self {
            stats_service,
            room_service,
            event_bus,
        }
    }
}

#[async_trait::async_trait]
impl RoomEventHandler for StatsRoomSubscriber {
    async fn handle_room_event(
        &self,
        room_id: &str,
        event: RoomEvent,
    ) -> Result<(), RoomEventError> {
        match event {
            RoomEvent::GameWon { winner, game, .. } => {
                let result = self
                    .stats_service
                    .process_completed_game(room_id, &game, &winner)
                    .await;
                match result {
                    Ok((_game_result, room_stats)) => {
                        // Emit StatsUpdated event so WebSocket subscribers can broadcast
                        self.event_bus
                            .emit_to_room(room_id, RoomEvent::StatsUpdated { room_stats })
                            .await;
                    }
                    Err(err) => {
                        tracing::error!(
                            ?err,
                            room_id,
                            "Failed to process game completion for stats"
                        );
                    }
                }
            }
            RoomEvent::PlayerLeft { .. } => match self.room_service.get_room(room_id).await {
                Ok(Some(room)) if room.player_uuids.is_empty() => {
                    if let Err(err) = self.stats_service.reset_room_stats(room_id).await {
                        tracing::error!(?err, room_id, "Failed to reset stats after room emptied");
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::error!(?err, room_id, "Failed to load room for stats reset");
                }
            },
            _ => {}
        }

        Ok(())
    }

    fn handler_name(&self) -> &'static str {
        "StatsRoomSubscriber"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bot::BotManager,
        game::{Card, Game},
        stats::{InMemoryGameHistoryRepository, InMemoryStatsRepository},
    };
    use tokio::sync::Mutex;

    #[derive(Default)]
    struct TestCollector {
        calls: Arc<Mutex<u32>>,
    }

    #[async_trait::async_trait]
    impl StatCollector for TestCollector {
        async fn collect(
            &self,
            _game: &Game,
            winner_uuid: &str,
        ) -> Result<Vec<CollectedData>, StatsError> {
            let mut guard = self.calls.lock().await;
            *guard += 1;
            Ok(vec![CollectedData::WinLoss {
                player_uuid: winner_uuid.to_string(),
                won: true,
            }])
        }
    }

    struct BonusScoreCalculator;

    impl ScoreCalculator for BonusScoreCalculator {
        fn calculate(
            &self,
            player_uuid: &str,
            _collected_data: &[CollectedData],
            context: &CalculationContext,
        ) -> i32 {
            let base = context
                .current_scores
                .get(player_uuid)
                .copied()
                .unwrap_or_default();
            base + 4
        }

        fn priority(&self) -> u32 {
            300
        }
    }

    fn card(code: &str) -> Card {
        Card::from_string(code).unwrap()
    }

    fn game_with_players(players: Vec<(String, String, Vec<Card>)>) -> Game {
        Game::new_game_with_cards("room".to_string(), players).unwrap()
    }

    #[tokio::test]
    async fn process_completed_game_returns_game_and_stats() {
        let repo = Arc::new(InMemoryStatsRepository::new());
        let service = StatsService::builder(repo.clone()).build();

        let game = game_with_players(vec![
            (
                "Alice".to_string(),
                "alice".to_string(),
                (1..=13).map(|_| card("3D")).collect(),
            ),
            (
                "Bob".to_string(),
                "bob".to_string(),
                vec![card("4H"), card("5S")],
            ),
        ]);

        let (game_result, room_stats) = service
            .process_completed_game("room", &game, "bob")
            .await
            .unwrap();

        assert_eq!(game_result.room_id, "room");
        assert_eq!(game_result.game_number, 1);
        assert!(room_stats.player_stats.get("bob").unwrap().wins > 0);
        assert_eq!(room_stats.games_played, 1);

        let alice = game_result
            .players
            .iter()
            .find(|p| p.uuid == "alice")
            .unwrap();
        assert!(alice.raw_score > 0);
        assert!(alice.final_score >= alice.raw_score);
    }

    #[tokio::test]
    async fn process_completed_game_captures_moves_and_player_behavior_metrics() {
        let repo = Arc::new(InMemoryStatsRepository::new());
        let service = StatsService::builder(repo).build();

        let mut game = game_with_players(vec![
            (
                "Alice".to_string(),
                "alice".to_string(),
                vec![card("3D"), card("4D")],
            ),
            (
                "Bob".to_string(),
                "bob".to_string(),
                vec![card("5H"), card("6H")],
            ),
        ]);

        game.play_cards("alice", &[card("3D")]).unwrap();
        game.play_cards("bob", &[]).unwrap();
        game.play_cards("alice", &[card("4D")]).unwrap();

        let (game_result, _) = service
            .process_completed_game("room", &game, "alice")
            .await
            .unwrap();

        assert_eq!(game_result.moves.len(), 3);
        let alice = game_result
            .players
            .iter()
            .find(|player| player.uuid == "alice")
            .unwrap();
        assert!(alice.won);
        assert_eq!(alice.turns_taken, 2);
        assert_eq!(alice.passes, 0);
        assert_eq!(alice.plays, 2);
        assert_eq!(alice.cards_played, 2);
        assert!(alice.started_first);

        let bob = game_result
            .players
            .iter()
            .find(|player| player.uuid == "bob")
            .unwrap();
        assert!(!bob.won);
        assert_eq!(bob.turns_taken, 1);
        assert_eq!(bob.passes, 1);
        assert_eq!(bob.plays, 0);
        assert_eq!(bob.cards_played, 0);
    }

    #[tokio::test]
    async fn duplicate_completed_game_does_not_double_count_room_stats() {
        let repo = Arc::new(InMemoryStatsRepository::new());
        let history_repo = Arc::new(InMemoryGameHistoryRepository::new());
        let service = StatsService::builder(repo.clone())
            .with_game_history_repository(history_repo)
            .build();

        let game = game_with_players(vec![
            ("Alice".to_string(), "alice".to_string(), vec![card("3D")]),
            ("Bob".to_string(), "bob".to_string(), vec![card("4H")]),
        ]);

        let (_, room_stats) = service
            .process_completed_game("room", &game, "alice")
            .await
            .unwrap();
        assert_eq!(room_stats.games_played, 1);

        let (_, room_stats) = service
            .process_completed_game("room", &game, "alice")
            .await
            .unwrap();
        assert_eq!(room_stats.games_played, 1);
    }

    #[tokio::test]
    async fn calculates_game_numbers_sequentially_per_room() {
        let repo = Arc::new(InMemoryStatsRepository::new());
        let service = StatsService::builder(repo.clone()).build();

        let game = game_with_players(vec![
            ("Alice".to_string(), "alice".to_string(), vec![card("3D")]),
            ("Bob".to_string(), "bob".to_string(), vec![card("4H")]),
        ]);

        let (first_game, _) = service
            .process_completed_game("room", &game, "alice")
            .await
            .unwrap();
        assert_eq!(first_game.game_number, 1);

        let (second_game, _) = service
            .process_completed_game("room", &game, "bob")
            .await
            .unwrap();
        assert_eq!(second_game.game_number, 2);
    }

    #[tokio::test]
    async fn detects_bot_participation() {
        let repo = Arc::new(InMemoryStatsRepository::new());
        let bot_manager = Arc::new(BotManager::new());
        let bot_player = bot_manager
            .create_bot("room".to_string(), crate::bot::types::BotDifficulty::Easy)
            .await
            .unwrap();

        let service = StatsService::builder(repo.clone())
            .with_bot_manager(bot_manager.clone())
            .build();

        let game = game_with_players(vec![
            (
                bot_player.name.clone(),
                bot_player.uuid.clone(),
                vec![card("3D")],
            ),
            (
                "Human A".to_string(),
                "human-a".to_string(),
                vec![card("4C")],
            ),
            (
                "Human B".to_string(),
                "human-b".to_string(),
                vec![card("5H")],
            ),
            (
                "Human C".to_string(),
                "human-c".to_string(),
                vec![card("6S")],
            ),
        ]);

        let (game_result, _) = service
            .process_completed_game("room", &game, &bot_player.uuid)
            .await
            .unwrap();

        assert!(game_result.had_bots);
    }

    #[tokio::test]
    async fn honors_custom_collectors_and_calculators() {
        let repo = Arc::new(InMemoryStatsRepository::new());
        let test_collector = Arc::new(TestCollector::default());
        let service = StatsService::builder(repo.clone())
            .with_collector(test_collector.clone())
            .with_calculator(Arc::new(BonusScoreCalculator))
            .build();

        let game = game_with_players(vec![(
            "Alice".to_string(),
            "alice".to_string(),
            vec![card("3D")],
        )]);

        let (game_result, _) = service
            .process_completed_game("room", &game, "alice")
            .await
            .unwrap();

        assert_eq!(game_result.players[0].raw_score, 1);
        assert_eq!(game_result.players[0].final_score, 5);

        let call_count = *test_collector.calls.lock().await;
        assert_eq!(call_count, 1);
    }

    const HUMAN_A: &str = "aaaaaaaa-0000-0000-0000-000000000000";
    const HUMAN_B: &str = "bbbbbbbb-0000-0000-0000-000000000000";
    const HUMAN_C: &str = "cccccccc-0000-0000-0000-000000000000";

    fn offline_game(number: u8, minutes_ago: i64) -> OfflineGame {
        let mut game =
            offline::tests::sample(&format!("00000000-0000-4000-8000-0000000000{number:02}"));
        // Whole seconds survive a database unchanged.
        game.finished_at =
            chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp() - minutes_ago * 60, 0)
                .unwrap();
        game
    }

    async fn games_of(
        service: &StatsService,
        player: &str,
    ) -> Vec<super::super::PlayerRecentGameSummary> {
        service
            .get_recent_games_for_player(player, 50, None, StatsGameFilter::All)
            .await
            .unwrap()
            .games
    }

    /// A game in a room between these two and two bots, won by the first.
    async fn online_game(service: &StatsService, room: &str, first: &str, second: &str) {
        let replayed = offline_game(99, 0).replay(first, "First").unwrap();
        let mut seats: Vec<_> = replayed
            .game
            .players()
            .iter()
            .map(|p| {
                let hand = replayed.game.starting_hands()[&p.uuid].clone();
                (p.name.clone(), p.uuid.clone(), hand)
            })
            .collect();
        seats[1].1 = second.to_string();
        let mut game = Game::new_game_with_cards(room.to_string(), seats).unwrap();
        for mv in replayed.game.move_log() {
            let player = game.current_player_turn();
            game.play_cards(&player, &mv.cards).unwrap();
        }
        service
            .process_completed_game(room, &game, first)
            .await
            .unwrap();
    }

    /// The same rules for both history repositories.
    pub async fn offline_history_rules(service: StatsService) {
        let record = |player: &'static str, game: OfflineGame| {
            let service = &service;
            async move {
                service
                    .record_offline_game(player, "Name", &game)
                    .await
                    .unwrap()
            }
        };

        // Saved once however often it is sent, and refused for anyone else.
        let first = offline_game(1, 30);
        assert!(record(HUMAN_A, first.clone()).await);
        assert!(record(HUMAN_A, first.clone()).await);
        assert!(!record(HUMAN_B, first.clone()).await);
        let mut unfinished = offline_game(2, 20);
        unfinished.moves.pop();
        assert!(!record(HUMAN_A, unfinished).await);
        assert_eq!(games_of(&service, HUMAN_A).await.len(), 1);
        assert!(games_of(&service, HUMAN_B).await.is_empty());

        // A time in the future becomes now, and the start is not known.
        let mut future = offline_game(3, 0);
        future.finished_at = chrono::Utc::now() + chrono::Duration::days(3);
        assert!(record(HUMAN_A, future).await);
        let stored = service
            .get_completed_game_for_player(HUMAN_A, "offline-00000000-0000-4000-8000-000000000003")
            .await
            .unwrap()
            .unwrap();
        assert!(stored.completed_at <= chrono::Utc::now());
        assert_eq!(stored.started_at, stored.completed_at);
        assert!(stored.had_bots);
        assert_eq!(stored.room_id, "offline");
        assert_eq!(stored.winner_uuid, HUMAN_A);
        // Three opponents with 13 cards each, doubled
        let scores: i32 = stored.players.iter().map(|p| p.final_score).sum();
        assert_eq!(scores, 78);

        // Downloads match what was uploaded, a page at a time.
        assert!(record(HUMAN_A, offline_game(4, 10)).await);
        let (page, next) = service.get_offline_games(HUMAN_A, 2, None).await.unwrap();
        let (rest, end) = service.get_offline_games(HUMAN_A, 2, next).await.unwrap();
        assert_eq!((page.len(), rest.len(), end), (2, 1, None));
        assert_eq!(rest[0].id, first.id);
        assert_eq!(rest[0].level, first.level);
        assert_eq!(rest[0].hands, first.hands);
        assert_eq!(rest[0].moves, first.moves);
        assert_eq!(rest[0].finished_at, first.finished_at);

        // Linking B to C moves B's games, but not one they both played.
        assert!(record(HUMAN_B, offline_game(5, 5)).await);
        online_game(&service, "solo", HUMAN_B, "bot-x").await;
        online_game(&service, "both", HUMAN_B, HUMAN_C).await;
        service.merge_player(HUMAN_B, HUMAN_C).await.unwrap();
        assert_eq!(games_of(&service, HUMAN_B).await.len(), 1);
        let merged = games_of(&service, HUMAN_C).await;
        assert_eq!(merged.len(), 3);
        assert_eq!(
            merged.iter().filter(|g| g.winner_uuid == HUMAN_C).count(),
            2
        );
        assert_eq!(
            merged.iter().filter(|g| g.winner_uuid == HUMAN_B).count(),
            1
        );
        let (moved, _) = service.get_offline_games(HUMAN_C, 50, None).await.unwrap();
        assert_eq!(moved.len(), 1);

        // Deleting keeps the game with another person, without the name.
        online_game(&service, "shared", HUMAN_A, HUMAN_C).await;
        let shared = games_of(&service, HUMAN_A).await[0].game_id.clone();
        service.delete_player(HUMAN_A).await.unwrap();
        assert!(games_of(&service, HUMAN_A).await.is_empty());
        assert!(service
            .get_player_profile_stats(HUMAN_A, "Name", StatsGameFilter::All)
            .await
            .unwrap()
            .is_none());
        assert_eq!(games_of(&service, HUMAN_C).await.len(), 4);
        let kept = service
            .get_completed_game_for_player(HUMAN_C, &shared)
            .await
            .unwrap()
            .unwrap();
        let deleted = kept
            .players
            .iter()
            .find(|p| p.player_uuid == kept.winner_uuid)
            .unwrap();
        assert_ne!(deleted.player_uuid, HUMAN_A);
        assert!(!deleted.is_bot);
        assert_eq!(deleted.display_name.as_deref(), Some("Deleted player"));
        assert!(kept.moves.iter().all(|mv| mv.player_uuid != HUMAN_A));
    }

    #[tokio::test]
    async fn offline_history_rules_in_memory() {
        let service = StatsService::builder(Arc::new(InMemoryStatsRepository::new()))
            .with_game_history_repository(Arc::new(InMemoryGameHistoryRepository::new()))
            .build();
        offline_history_rules(service).await;
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn offline_history_rules_in_postgres(pool: sqlx::PgPool) {
        use crate::stats::{PostgresGameHistoryRepository, PostgresStatsRepository};
        let service = StatsService::builder(Arc::new(PostgresStatsRepository::new(pool.clone())))
            .with_game_history_repository(Arc::new(PostgresGameHistoryRepository::new(
                pool.clone(),
            )))
            .build();
        offline_history_rules(service).await;

        // Every total belongs to a player who still has games or is a bot.
        let left: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM player_profile_stats WHERE player_uuid = ANY($1)",
        )
        .bind(vec![HUMAN_A.to_string()])
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(left, 0);
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn feedback_moves_and_is_deleted_in_postgres(pool: sqlx::PgPool) {
        use crate::feedback::{
            FeedbackRepository, FeedbackService, PostgresFeedbackRepository, SubmitFeedbackRequest,
        };
        let repository = Arc::new(PostgresFeedbackRepository::new(pool));
        let service = FeedbackService::new(repository.clone());
        let request: SubmitFeedbackRequest =
            serde_json::from_value(serde_json::json!({ "rating": "up" })).unwrap();
        service.submit(HUMAN_B, HUMAN_B, request).await.unwrap();
        service.merge_player(HUMAN_B, HUMAN_A).await.unwrap();
        assert!(repository.has_submitted(HUMAN_A).await.unwrap());
        assert!(!repository.has_submitted(HUMAN_B).await.unwrap());
        service.delete_player(HUMAN_A).await.unwrap();
        assert!(!repository.has_submitted(HUMAN_A).await.unwrap());
    }
}
