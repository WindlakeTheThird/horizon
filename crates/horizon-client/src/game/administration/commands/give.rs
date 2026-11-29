//! `/give`'s handing over of one stack.
use super::{Game, Target};
use horizon_client::items::ItemStack;

impl Game<'_> {
    /// Observe the target after the command's player turn has returned its inventory.
    pub(super) fn observe_give<R>(
        &mut self,
        conn: Option<u32>,
        give: impl FnOnce(&mut Self) -> R,
    ) -> R {
        use horizon_core::provenance::{Actor, Cause};
        if let Some(conn) = conn.filter(|conn| self.lan_acting == Some(*conn))
            && self
                .lan
                .as_ref()
                .is_some_and(|host| host.hub.provenance_on())
        {
            return self.observe_acting_give(conn, give);
        }
        let before = conn.and_then(|conn| self.provenance_player_before(conn, None));
        let by = before.as_ref().and_then(|_| {
            self.lan_acting
                .and_then(|source| self.command_guest(source).map(|g| g.uuid))
        });
        let result = give(self);
        if let Some(before) = before {
            self.provenance_player_after(before, Cause::Command, Some(Actor::Command { by }));
        }
        result
    }

    fn observe_acting_give<R>(&mut self, conn: u32, give: impl FnOnce(&mut Self) -> R) -> R {
        use horizon_client::lan::provenance::View;
        use horizon_core::provenance::{Actor, Cause, Location, Transaction};

        let Some(host) = self.lan.as_mut() else {
            return give(self);
        };
        let Some(player) = host.hub.guest(conn).map(|guest| guest.uuid) else {
            return give(self);
        };
        let Some(observer) = host.hub.provenance_host_mut() else {
            return give(self);
        };
        let visit = |view: &mut View<'_>, inventory: &mut [Option<ItemStack>]| {
            for (slot, stack) in inventory.iter_mut().enumerate() {
                view.slot(
                    Location::PlayerSlot {
                        player,
                        slot: slot as u16,
                    },
                    stack,
                );
            }
        };
        let max = |stack: &ItemStack| stack.max_stack_size(world_items!(self));
        let mut before = observer.snapshot(&max);
        visit(&mut before, &mut self.inventory);
        let before = before.finish();
        let result = give(self);
        if let Some(host) = self.lan.as_mut() {
            let tick = host.hub.ticks;
            if let Some(observer) = host.hub.provenance_host_mut() {
                let max = |stack: &ItemStack| stack.max_stack_size(world_items!(self));
                let mut after = observer.hygiene_and_collect(&max);
                visit(&mut after, &mut self.inventory);
                let after = after.finish();
                observer.transaction(&Transaction {
                    tick,
                    actor: Actor::Command { by: Some(player) },
                    cause: Cause::Command,
                    closed: false,
                    before: &before,
                    after: &after,
                    destroyed: &[],
                });
            }
        }
        result
    }

    /// `GiveCommand.giveItem`'s handing over of one stack to the acting player:
    /// `Inventory.add`, then what did not fit thrown from the eyes with no pickup delay and
    /// `owner` (the player's UUID) its only taker, or the fake item `makeFakeItem` flashes
    /// and the pickup sound when it all went in.
    pub(in crate::game) fn give_acting_stack(&mut self, stack: ItemStack, owner: Option<[i32; 4]>) {
        let uuid = self.native_acting_id();
        self.journal_player(uuid);
        // `GiveCommand.giveItem` flashes `prototypeItemStack.copy()`: one item.
        let mut flash = stack.clone();
        flash.count = 1;
        let left = self.add_stack_to_inventory(stack);
        // At the player who gets them.
        if let Some(rest) = left {
            let uuid = self.native_acting_id();
            self.after_commit(crate::game::transactions::After::GiveRest(
                uuid, rest, owner,
            ));
        } else {
            let uuid = self.native_acting_id();
            self.after_commit(crate::game::transactions::After::GivePickup(uuid, flash));
        }
    }
    pub(in crate::game) fn give_pickup(&mut self, stack: ItemStack) {
        let p = self
            .target_position(Target::Player)
            .unwrap_or(self.source_position());
        // ItemEntity.makeFakeItem: the item only flashes out of the player's
        // head, and the pickup sound plays.
        let ItemStack {
            item,
            damage,
            extra,
            ..
        } = stack;
        self.give_flash(&item, damage, extra, p);
    }
    pub(in crate::game) fn give_remainder(&mut self, rest: ItemStack, owner: Option<[i32; 4]>) {
        let p = self
            .target_position(Target::Player)
            .unwrap_or(self.source_position());
        // Inventory full: Player.createItemStackToDrop (thrown from
        // the eyes), then setNoPickUpDelay and setTarget(player).
        let eye = self.eye_position().unwrap_or([
            p[0],
            p[1] + self.target_eye_height(Target::Player),
            p[2],
        ]);
        if let Some(id) = self.throw_from_eyes(rest, eye, false, false)
            && let Some(item) = self.dropped_item_mut(id)
        {
            item.thrower = None;
            item.pickup_delay = 0;
            item.target = owner;
        }
    }
}
